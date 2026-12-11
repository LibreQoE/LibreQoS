//! Read-only CPU / NUMA / SMT topology inspection for pre-install guidance.
//!
//! Strictly non-blocking: BIOS/NUMA findings are surfaced as either a `WARN`
//! (when a multi-socket host exposes only 1 NUMA node, indicating BIOS Node /
//! Memory Interleaving is hiding NUMA locality) or informational `note:` lines
//! (SMT/Hyper-Threading enabled, or high-node-count NPS4/SNC splits with few
//! cores per node). Never blocks an install.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Summary of the host's online CPU, SMT, socket, and NUMA topology.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuTopology {
    /// Online logical CPUs under `devices/system/cpu/cpu*`.
    pub logical_cpus: u32,
    /// HT-collapsed physical cores across all online CPUs.
    pub physical_cores: u32,
    /// Distinct `topology/physical_package_id` values among online CPUs.
    pub physical_packages: u32,
    /// Online NUMA nodes reported by `devices/system/node/online` (or `node*`
    /// directories when `online` is absent). Zero when NUMA sysfs is absent.
    pub online_numa_nodes: u32,
    /// Smallest physical-core count observed on any populated NUMA node (when
    /// per-CPU `node<N>` entries are present).
    pub min_physical_cores_per_node: Option<u32>,
    /// True when the host appears to be a virtualized guest (`hypervisor` CPU
    /// flag or `/sys/hypervisor/type`), where multi-vSocket + single-NUMA-node
    /// is normal and must not trigger the bare-metal BIOS interleaving warning.
    pub virtualized: bool,
}

impl CpuTopology {
    /// True when more than one logical CPU maps onto the same physical core.
    pub fn smt_enabled(&self) -> bool {
        self.physical_cores > 0 && self.logical_cpus > self.physical_cores
    }

    /// Non-blocking `WARN` when a bare-metal multi-socket server exposes only
    /// a single NUMA node — the classic signature of BIOS Node / Memory
    /// Interleaving, which hides socket locality from Linux and DPDK.
    /// Suppressed on virtualized guests where multi-vSocket with `numa=0` is
    /// a normal hypervisor default.
    pub fn interleaving_warning(&self) -> Option<String> {
        if !self.virtualized && self.physical_packages > 1 && self.online_numa_nodes == 1 {
            Some(format!(
                "detected {} physical CPU sockets but only 1 NUMA node — BIOS Node/Memory \
                 Interleaving appears to be enabled, which hides NUMA locality from Linux and \
                 DPDK and causes silent cross-socket memory traffic; disable Node/Memory \
                 Interleaving in BIOS (docs/v3/requirements.md)",
                self.physical_packages
            ))
        } else {
            None
        }
    }

    /// Informational `note:` when Hyper-Threading / SMT is enabled. Never a
    /// `WARN` or `BLOCK`: LibreQoS v3 already avoids HT siblings automatically
    /// up to the NIC NUMA node's available dedicated physical cores.
    pub fn smt_advisory(&self) -> Option<String> {
        if !self.smt_enabled() {
            return None;
        }
        Some(format!(
            "Hyper-Threading/SMT is enabled ({} logical CPUs across {} physical cores); \
             LibreQoS v3 automatically avoids HT siblings up to the NIC NUMA node's available \
             dedicated physical cores, and disabling SMT/HT in BIOS is recommended for peak \
             deterministic throughput (docs/v3/requirements.md)",
            self.logical_cpus, self.physical_cores
        ))
    }

    /// Informational `note:` when the host exposes sub-socket NUMA splitting
    /// (`online_numa_nodes > physical_packages`) with 4+ NUMA nodes and <= 8
    /// physical cores per node (e.g. AMD EPYC NPS4 or Xeon Sub-NUMA
    /// Clustering), where a single dataplane NIC can see fewer local cores
    /// than under NPS1/NPS2.
    pub fn nps_advisory(&self) -> Option<String> {
        let min_cores = self.min_physical_cores_per_node?;
        if self.physical_packages > 0
            && self.online_numa_nodes > self.physical_packages
            && self.online_numa_nodes >= 4
            && min_cores <= 8
        {
            Some(format!(
                "host exposes {} NUMA nodes across {} socket(s) with as few as {} physical cores \
                 per node (e.g. AMD EPYC NPS4 or Xeon Sub-NUMA Clustering); if a single dataplane \
                 NIC needs more local workers, consider NPS1 or NPS2 in BIOS (docs/v3/requirements.md)",
                self.online_numa_nodes, self.physical_packages, min_cores
            ))
        } else {
            None
        }
    }
}

/// Probe the running host's `/sys` and `/proc/cpuinfo`.
pub fn probe() -> CpuTopology {
    probe_with(Path::new("/sys"), Path::new("/proc/cpuinfo"))
}

/// Hermetic testable probe over an explicit sysfs root (assumes bare-metal
/// unless `<sysfs_root>/hypervisor/type` is present).
pub fn probe_at(sysfs_root: &Path) -> CpuTopology {
    probe_with(sysfs_root, &sysfs_root.join("nonexistent_cpuinfo"))
}

/// Hermetic testable probe over explicit sysfs root and `cpuinfo` path.
pub fn probe_with(sysfs_root: &Path, cpuinfo_path: &Path) -> CpuTopology {
    let cpu_root = sysfs_root.join("devices/system/cpu");
    let mut logical_cpus: u32 = 0;
    let mut cores: BTreeSet<CoreKey> = BTreeSet::new();
    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut cores_by_node: BTreeMap<u32, BTreeSet<CoreKey>> = BTreeMap::new();
    let mut topology_seen = false;

    if let Ok(entries) = std::fs::read_dir(&cpu_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(tail) = name.strip_prefix("cpu") else {
                continue;
            };
            if tail.is_empty() || !tail.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let cpu_dir = entry.path();
            if !cpu_is_online(&cpu_dir) {
                continue;
            }
            logical_cpus = logical_cpus.saturating_add(1);

            let topo = cpu_dir.join("topology");
            let core_key = if topo.exists() {
                topology_seen = true;
                if let Some(pkg) = read_trimmed(&topo.join("physical_package_id")) {
                    packages.insert(pkg);
                }
                if let Some(siblings) = read_trimmed(&topo.join("thread_siblings_list"))
                    && let Some(min_cpu) = parse_cpu_list_min(&siblings)
                {
                    Some(CoreKey::SiblingMin(min_cpu))
                } else {
                    let pkg = read_trimmed(&topo.join("physical_package_id")).unwrap_or_default();
                    let core = read_trimmed(&topo.join("core_id")).unwrap_or_default();
                    Some(CoreKey::PackageCore(pkg, core))
                }
            } else {
                None
            };

            if let Some(ref key) = core_key {
                cores.insert(key.clone());
                if let Some(node_id) = cpu_numa_node(&cpu_dir) {
                    cores_by_node.entry(node_id).or_default().insert(key.clone());
                }
            }
        }
    }

    let physical_cores = if topology_seen {
        cores.len() as u32
    } else {
        logical_cpus
    };
    let online_numa_nodes = count_online_numa_nodes(&sysfs_root.join("devices/system/node"));
    let min_physical_cores_per_node = cores_by_node
        .values()
        .map(|set| set.len() as u32)
        .filter(|&n| n > 0)
        .min();

    let virtualized = detect_virtualized(sysfs_root, cpuinfo_path);

    CpuTopology {
        logical_cpus,
        physical_cores,
        physical_packages: packages.len() as u32,
        online_numa_nodes,
        min_physical_cores_per_node,
        virtualized,
    }
}

fn detect_virtualized(sysfs_root: &Path, cpuinfo_path: &Path) -> bool {
    if read_trimmed(&sysfs_root.join("hypervisor/type")).is_some() {
        return true;
    }
    if let Ok(cpuinfo) = std::fs::read_to_string(cpuinfo_path) {
        for line in cpuinfo.lines() {
            if let Some((key, val)) = line.split_once(':')
                && key.trim() == "flags"
                && val.split_whitespace().any(|flag| flag == "hypervisor")
            {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CoreKey {
    SiblingMin(u32),
    PackageCore(String, String),
}

fn read_trimmed(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn cpu_is_online(cpu_dir: &Path) -> bool {
    match std::fs::read_to_string(cpu_dir.join("online")) {
        Ok(val) => val.trim() != "0",
        Err(_) => true,
    }
}

fn cpu_numa_node(cpu_dir: &Path) -> Option<u32> {
    let entries = std::fs::read_dir(cpu_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(tail) = name.strip_prefix("node") else {
            continue;
        };
        if !tail.is_empty()
            && tail.chars().all(|c| c.is_ascii_digit())
            && entry.path().is_dir()
            && let Ok(id) = tail.parse::<u32>()
        {
            return Some(id);
        }
    }
    None
}

fn parse_cpu_list_min(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut min_cpu: Option<u32> = None;
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let lo = if let Some((a, b)) = part.split_once('-') {
            let a = a.trim().parse::<u32>().ok()?;
            let b = b.trim().parse::<u32>().ok()?;
            if a > b {
                return None;
            }
            a
        } else {
            part.parse::<u32>().ok()?
        };
        min_cpu = Some(min_cpu.map_or(lo, |cur| cur.min(lo)));
    }
    min_cpu
}

/// Count IDs in a Linux sysfs range list such as `"0"`, `"0-1"`, `"0,2-3"`.
fn parse_id_list_count(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let mut ids: BTreeSet<u32> = BTreeSet::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        if let Some((a, b)) = part.split_once('-') {
            let a = a.trim().parse::<u32>().ok()?;
            let b = b.trim().parse::<u32>().ok()?;
            if a > b || b - a > 1024 {
                return None;
            }
            for id in a..=b {
                ids.insert(id);
            }
        } else {
            ids.insert(part.parse::<u32>().ok()?);
        }
    }
    Some(ids.len() as u32)
}

fn count_online_numa_nodes(node_root: &Path) -> u32 {
    if let Ok(raw) = std::fs::read_to_string(node_root.join("online"))
        && let Some(count) = parse_id_list_count(&raw)
    {
        return count;
    }
    let Ok(entries) = std::fs::read_dir(node_root) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("node")
                .is_some_and(|tail| !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()))
                && entry.path().is_dir()
        })
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "lqos_preflight_cpu_{}_{}",
                std::process::id(),
                id
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn add_cpu(&self, cpu: u32, pkg: u32, core: u32, siblings: &str, node: Option<u32>) {
            let dir = self.0.join(format!("devices/system/cpu/cpu{cpu}"));
            let topo = dir.join("topology");
            std::fs::create_dir_all(&topo).unwrap();
            std::fs::write(topo.join("physical_package_id"), format!("{pkg}\n")).unwrap();
            std::fs::write(topo.join("core_id"), format!("{core}\n")).unwrap();
            std::fs::write(topo.join("thread_siblings_list"), format!("{siblings}\n")).unwrap();
            if let Some(n) = node {
                std::fs::create_dir_all(dir.join(format!("node{n}"))).unwrap();
            }
        }

        fn set_online_nodes(&self, list: &str) {
            let dir = self.0.join("devices/system/node");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("online"), format!("{list}\n")).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn single_socket_no_smt_is_completely_clean() {
        let sys = Scratch::new();
        sys.set_online_nodes("0");
        for cpu in 0..16 {
            sys.add_cpu(cpu, 0, cpu, &cpu.to_string(), Some(0));
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.logical_cpus, 16);
        assert_eq!(topo.physical_cores, 16);
        assert_eq!(topo.physical_packages, 1);
        assert_eq!(topo.online_numa_nodes, 1);
        assert!(!topo.smt_enabled());
        assert!(topo.interleaving_warning().is_none());
        assert!(topo.smt_advisory().is_none());
        assert!(topo.nps_advisory().is_none());
    }

    #[test]
    fn dual_socket_proper_numa_with_smt_advises_without_warning() {
        let sys = Scratch::new();
        sys.set_online_nodes("0-1");
        for cpu in 0..72u32 {
            let node = cpu % 2;
            let base = cpu % 36;
            let sib = base + 36;
            sys.add_cpu(cpu, node, base / 2, &format!("{base},{sib}"), Some(node));
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.logical_cpus, 72);
        assert_eq!(topo.physical_cores, 36);
        assert_eq!(topo.physical_packages, 2);
        assert_eq!(topo.online_numa_nodes, 2);
        assert_eq!(topo.min_physical_cores_per_node, Some(18));
        assert!(topo.interleaving_warning().is_none());
        let smt = topo.smt_advisory().expect("SMT note expected");
        assert!(smt.contains("72 logical CPUs across 36 physical cores"));
        assert!(topo.nps_advisory().is_none());
    }

    #[test]
    fn dual_socket_node_interleaving_triggers_non_blocking_warning() {
        let sys = Scratch::new();
        // Two physical sockets collapsed into one NUMA node -> BIOS interleaving.
        sys.set_online_nodes("0");
        for cpu in 0..32u32 {
            let pkg = cpu / 16;
            sys.add_cpu(cpu, pkg, cpu % 16, &cpu.to_string(), Some(0));
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.physical_packages, 2);
        assert_eq!(topo.online_numa_nodes, 1);
        let warn = topo
            .interleaving_warning()
            .expect("Node Interleaving warning expected");
        assert!(warn.contains("2 physical CPU sockets"));
        assert!(warn.contains("Node/Memory Interleaving"));
        assert!(topo.smt_advisory().is_none());
    }

    #[test]
    fn epyc_nps4_with_small_nodes_emits_informational_note() {
        let sys = Scratch::new();
        sys.set_online_nodes("0-3");
        for node in 0..4u32 {
            for c in 0..8u32 {
                let cpu = node * 8 + c;
                sys.add_cpu(cpu, 0, cpu, &cpu.to_string(), Some(node));
            }
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.online_numa_nodes, 4);
        assert_eq!(topo.min_physical_cores_per_node, Some(8));
        assert!(topo.interleaving_warning().is_none());
        let note = topo.nps_advisory().expect("NPS4 note expected");
        assert!(note.contains("4 NUMA nodes"));
        assert!(note.contains("8 physical cores per node"));
    }

    #[test]
    fn non_numa_kernel_without_node_sysfs_does_not_false_warn() {
        let sys = Scratch::new();
        for cpu in 0..4u32 {
            sys.add_cpu(cpu, cpu / 2, cpu % 2, &cpu.to_string(), None);
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.online_numa_nodes, 0);
        assert!(topo.interleaving_warning().is_none());
    }

    #[test]
    fn multi_vsocket_vm_suppresses_bios_interleaving_warning() {
        let sys = Scratch::new();
        sys.set_online_nodes("0");
        for cpu in 0..8u32 {
            sys.add_cpu(cpu, cpu / 4, cpu % 4, &cpu.to_string(), Some(0));
        }
        let cpuinfo = sys.0.join("cpuinfo");
        std::fs::write(
            &cpuinfo,
            "processor\t: 0\nflags\t\t: fpu vme sse2 avx2 hypervisor\n",
        )
        .unwrap();
        let topo = probe_with(&sys.0, &cpuinfo);
        assert!(topo.virtualized);
        assert_eq!(topo.physical_packages, 2);
        assert_eq!(topo.online_numa_nodes, 1);
        assert!(topo.interleaving_warning().is_none());
    }

    #[test]
    fn four_socket_four_node_host_does_not_emit_nps_advisory() {
        let sys = Scratch::new();
        sys.set_online_nodes("0-3");
        for sock in 0..4u32 {
            for c in 0..8u32 {
                let cpu = sock * 8 + c;
                sys.add_cpu(cpu, sock, c, &cpu.to_string(), Some(sock));
            }
        }
        let topo = probe_at(&sys.0);
        assert_eq!(topo.physical_packages, 4);
        assert_eq!(topo.online_numa_nodes, 4);
        assert!(topo.nps_advisory().is_none());
    }

    #[test]
    fn offline_cpus_are_excluded() {
        let sys = Scratch::new();
        sys.set_online_nodes("0");
        sys.add_cpu(0, 0, 0, "0,1", Some(0));
        sys.add_cpu(1, 0, 0, "0,1", Some(0));
        std::fs::write(sys.0.join("devices/system/cpu/cpu1/online"), "0\n").unwrap();
        let topo = probe_at(&sys.0);
        assert_eq!(topo.logical_cpus, 1);
        assert_eq!(topo.physical_cores, 1);
        assert!(!topo.smt_enabled());
    }
}
