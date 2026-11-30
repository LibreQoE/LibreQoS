//! The NIC determinism plan (`docs/nic_determinism_card.md` §2a): compute and
//! print the WHOLE bind plan with pure reads, so the operator pre-approves a
//! plan instead of discovering the NIC surface by trial-and-error.
//!
//! The bind-mode decision tree (the card §1, the driver's IOMMU ruling #2):
//! 1. IOMMU present -> `vfio-pci` (the free hardening).
//! 2. IOMMU absent -> `vfio-pci` + `enable_unsafe_noiommu_mode=1` — the
//!    SUPPORTED DEFAULT (no reboot demanded; the DMA tradeoff is disclosed).
//! 3. vfio unavailable -> `uio_pci_generic` (the legacy fallback; disclosed).
//!
//! Anything outside the tested matrix prints UNTESTED honestly.

use std::path::Path;

/// The canonical PMD directory the package ships (the wrapper also exports
/// `RTE_EAL_PMD_PATH` to it).
pub const PMD_DIR: &str = "/usr/libexec/libreqos/pmds";

/// The read-only facts the bind-mode decision needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindFacts {
    /// `/sys/kernel/iommu_groups` is non-empty.
    pub iommu: bool,
    /// `vfio-pci` is loaded or loadable.
    pub vfio_available: bool,
    /// `uio_pci_generic` is loaded or loadable.
    pub uio_available: bool,
}

/// The selected bind mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindMode {
    /// IOMMU present; plain vfio-pci.
    Vfio,
    /// IOMMU absent; vfio-pci with unsafe-noiommu (the supported default).
    VfioNoiommu,
    /// vfio unavailable; the legacy uio fallback.
    Uio,
    /// Outside the tested matrix; disclosed honestly.
    Untested(String),
}

impl BindMode {
    /// A one-line operator label.
    pub fn label(&self) -> String {
        match self {
            BindMode::Vfio => "vfio-pci (IOMMU present — the free hardening)".to_string(),
            BindMode::VfioNoiommu => {
                "vfio-pci + enable_unsafe_noiommu_mode=1 (IOMMU absent — the supported \
                 default; the DMA-isolation tradeoff is disclosed in the docs)"
                    .to_string()
            }
            BindMode::Uio => {
                "uio_pci_generic (vfio unavailable — the legacy fallback; disclosed)".to_string()
            }
            BindMode::Untested(why) => format!("UNTESTED ({why})"),
        }
    }

    /// True for the honest-untested class.
    pub fn is_untested(&self) -> bool {
        matches!(self, BindMode::Untested(_))
    }
}

/// The bind-mode decision (the card §1); pure so it is unit-testable.
pub fn bind_mode(facts: BindFacts) -> BindMode {
    if facts.iommu && facts.vfio_available {
        BindMode::Vfio
    } else if facts.vfio_available {
        BindMode::VfioNoiommu
    } else if facts.uio_available {
        BindMode::Uio
    } else {
        BindMode::Untested(
            "neither vfio-pci nor uio_pci_generic is available on this host".to_string(),
        )
    }
}

/// The computed NIC plan (the preflight prints it; the operator pre-approves).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicPlan {
    /// The configured dataplane interfaces (`to_internet`, `to_network`, or
    /// `2*N` wire interfaces in `(wan, lan)` order).
    pub pair: Vec<String>,
    /// The resolved PCI BDFs in the same order as `pair`, when resolvable.
    pub bdfs: Vec<String>,
    /// Resolved `(bdf, numa_node)` entries for BDFs reporting `numa_node >= 0`.
    pub numa_nodes: Vec<(String, i32)>,
    /// The bind mode.
    pub mode: BindMode,
    /// The PMD search directory.
    pub pmd_dir: String,
    /// Whether the PMD directory exists on this host.
    pub pmd_present: bool,
}

impl NicPlan {
    /// A stable one-line summary of the orientation, for the printout.
    pub fn orientation(&self) -> String {
        if self.bdfs.len() == 2 {
            format!("{} (WAN) + {} (LAN)", self.bdfs[0], self.bdfs[1])
        } else if self.bdfs.len() >= 4 && self.bdfs.len() % 2 == 0 {
            self.bdfs
                .chunks_exact(2)
                .enumerate()
                .map(|(idx, pair)| format!("wire {idx}: {} (WAN) <-> {} (LAN)", pair[0], pair[1]))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            "unresolved (NICs already bound, or not a PCI pair)".to_string()
        }
    }

    /// lqos-74t.205 (L7): returns a blocking error message when a multi-wire
    /// deployment's resolved NICs span more than one NUMA node.
    pub fn numa_mismatch(&self) -> Option<String> {
        if self.pair.len() <= 2 {
            return None;
        }
        let mut first: Option<(&str, i32)> = None;
        for (bdf, node) in &self.numa_nodes {
            if *node < 0 {
                continue;
            }
            match first {
                None => first = Some((bdf.as_str(), *node)),
                Some((first_bdf, first_node)) if first_node != *node => {
                    return Some(format!(
                        "all Wires dataplane NICs must share one NUMA node (L7): \
                         {first_bdf} is on NUMA node {first_node}, {bdf} is on NUMA node {node}"
                    ));
                }
                Some(_) => {}
            }
        }
        None
    }
}

fn is_pci_bdf(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 12
        && b[0..4].iter().all(u8::is_ascii_hexdigit)
        && b[4] == b':'
        && b[5..7].iter().all(u8::is_ascii_hexdigit)
        && b[7] == b':'
        && b[8..10].iter().all(u8::is_ascii_hexdigit)
        && b[10] == b'.'
        && (b'0'..=b'7').contains(&b[11])
}

fn pci_numa_node_at(sysfs: &Path, bdf: &str) -> Option<i32> {
    let raw = std::fs::read_to_string(sysfs.join("bus/pci/devices").join(bdf).join("numa_node"))
        .ok()?;
    let node = raw.trim().parse::<i32>().ok()?;
    (node >= 0).then_some(node)
}

/// Resolve a configured interface to its PCI BDF (`/sys/class/net/<iface>/device`),
/// or pass through an already-formatted PCI BDF. Valid only BEFORE the bind
/// when given a netdev name (the netdev vanishes after it).
pub fn bdf_from_iface(iface: &str) -> Option<String> {
    bdf_from_iface_at(Path::new("/sys"), iface)
}

fn bdf_from_iface_at(sysfs: &Path, iface: &str) -> Option<String> {
    let iface = iface.trim();
    if iface.is_empty() {
        return None;
    }
    if is_pci_bdf(iface) {
        return Some(iface.to_ascii_lowercase());
    }
    let target = std::fs::read_link(sysfs.join("class/net").join(iface).join("device")).ok()?;
    target
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToOwned::to_owned)
}

/// Gather the bind facts from the running host (read-only).
pub fn probe_bind_facts() -> BindFacts {
    BindFacts {
        iommu: iommu_present(),
        vfio_available: driver_available("vfio-pci"),
        uio_available: driver_available("uio_pci_generic"),
    }
}

/// The plan for a configured pair (pure except the read-only probes).
pub fn check(pair: &[String]) -> NicPlan {
    check_with(pair, probe_bind_facts(), Path::new(PMD_DIR).is_dir())
}

/// The testable surface: plan from explicit facts.
pub fn check_with(pair: &[String], facts: BindFacts, pmd_present: bool) -> NicPlan {
    check_with_sysfs(pair, facts, pmd_present, Path::new("/sys"))
}

/// Hermetic testable surface over an explicit sysfs root.
pub fn check_with_sysfs(
    pair: &[String],
    facts: BindFacts,
    pmd_present: bool,
    sysfs: &Path,
) -> NicPlan {
    let bdfs: Vec<String> = pair
        .iter()
        .filter_map(|iface| bdf_from_iface_at(sysfs, iface))
        .collect();
    let numa_nodes: Vec<(String, i32)> = bdfs
        .iter()
        .filter_map(|bdf| pci_numa_node_at(sysfs, bdf).map(|node| (bdf.clone(), node)))
        .collect();
    NicPlan {
        pair: pair.to_vec(),
        bdfs,
        numa_nodes,
        mode: bind_mode(facts),
        pmd_dir: PMD_DIR.to_string(),
        pmd_present,
    }
}

fn iommu_present() -> bool {
    std::fs::read_dir("/sys/kernel/iommu_groups")
        .map(|entries| entries.flatten().next().is_some())
        .unwrap_or(false)
}

/// True when a PCI driver is registered now, or its module is loadable.
fn driver_available(driver: &str) -> bool {
    if Path::new(&format!("/sys/bus/pci/drivers/{driver}")).exists() {
        return true;
    }
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let release = release.trim();
    if release.is_empty() {
        return false;
    }
    let Ok(dep) = std::fs::read_to_string(format!("/lib/modules/{release}/modules.dep")) else {
        return false;
    };
    let module = driver.replace('-', "_");
    dep.lines()
        .any(|line| line.contains(&format!("{module}.ko")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_tree_matches_the_card() {
        assert_eq!(
            bind_mode(BindFacts {
                iommu: true,
                vfio_available: true,
                uio_available: true
            }),
            BindMode::Vfio
        );
        assert_eq!(
            bind_mode(BindFacts {
                iommu: false,
                vfio_available: true,
                uio_available: true
            }),
            BindMode::VfioNoiommu
        );
        assert_eq!(
            bind_mode(BindFacts {
                iommu: false,
                vfio_available: false,
                uio_available: true
            }),
            BindMode::Uio
        );
        assert!(
            bind_mode(BindFacts {
                iommu: false,
                vfio_available: false,
                uio_available: false
            })
            .is_untested()
        );
    }

    #[test]
    fn the_plan_summarizes_orientation_and_pmd() {
        let facts = BindFacts {
            iommu: false,
            vfio_available: true,
            uio_available: true,
        };
        let plan = check_with(&[], facts, true);
        assert!(plan.mode == BindMode::VfioNoiommu);
        assert!(plan.pmd_present);
        assert!(plan.orientation().contains("unresolved"));
    }

    #[test]
    fn the_iommu_absent_default_is_the_noiommu_mode() {
        let plan = check_with(
            &[],
            BindFacts {
                iommu: false,
                vfio_available: true,
                uio_available: true,
            },
            false,
        );
        assert!(plan.mode.label().contains("enable_unsafe_noiommu_mode=1"));
    }

    #[test]
    fn multi_wire_plan_formats_orientation_and_checks_single_numa() {
        let root = std::env::temp_dir().join(format!("lqos_preflight_wires_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (bdf, numa) in [
            ("0000:01:00.0", "0"),
            ("0000:01:00.1", "0"),
            ("0000:02:00.0", "0"),
            ("0000:02:00.1", "0"),
            ("0000:81:00.0", "1"),
            ("0000:81:00.1", "1"),
        ] {
            let dir = root.join("bus/pci/devices").join(bdf);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("numa_node"), numa).unwrap();
        }
        let facts = BindFacts {
            iommu: true,
            vfio_available: true,
            uio_available: true,
        };
        let same_numa = check_with_sysfs(
            &[
                "0000:01:00.0".into(),
                "0000:01:00.1".into(),
                "0000:02:00.0".into(),
                "0000:02:00.1".into(),
            ],
            facts,
            true,
            &root,
        );
        assert_eq!(same_numa.bdfs.len(), 4);
        assert!(same_numa.orientation().contains("wire 0:"));
        assert!(same_numa.orientation().contains("wire 1:"));
        assert!(same_numa.numa_mismatch().is_none());

        let cross_numa = check_with_sysfs(
            &[
                "0000:01:00.0".into(),
                "0000:01:00.1".into(),
                "0000:81:00.0".into(),
                "0000:81:00.1".into(),
            ],
            facts,
            true,
            &root,
        );
        let msg = cross_numa.numa_mismatch().expect("cross-NUMA mismatch");
        assert!(msg.contains("NUMA"), "{msg}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
