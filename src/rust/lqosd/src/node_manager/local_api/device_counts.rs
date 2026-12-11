use crate::node_manager::local_api::ethernet_caps::ethernet_caps_impact_summary;
use crate::node_manager::local_api::unknown_ips::get_unknown_ips;
use serde::Serialize;

#[derive(Serialize, Debug, Clone)]
pub struct DeviceCount {
    pub shaped_devices: usize,
    pub unknown_ips: usize,
    pub mapped_circuits: usize,
    pub active_virtual_lanes: usize,
    pub virtual_lanes_enabled: bool,
    pub ethernet_caps: u32,
}

pub fn device_count() -> DeviceCount {
    let shaped_devices = lqos_network_devices::shaped_devices_catalog();
    let virtual_lanes_enabled = lqos_config::load_config()
        .map(|c| c.tuning.virtual_lanes_enabled)
        .unwrap_or(false);

    DeviceCount {
        shaped_devices: shaped_devices.devices_len(),
        unknown_ips: get_unknown_ips().len(),
        mapped_circuits: lqos_network_devices::mapped_circuit_count(),
        active_virtual_lanes: crate::bridge_analytics::active_virtual_lanes_count(),
        virtual_lanes_enabled,
        ethernet_caps: ethernet_caps_impact_summary().0.total_capped,
    }
}
