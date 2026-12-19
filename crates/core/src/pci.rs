use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SYS_PCI_DEVICES: &str = "/sys/bus/pci/devices";
const SYS_IOMMU_GROUPS: &str = "/sys/kernel/iommu_groups";
const DEV_DRI_BY_PATH: &str = "/dev/dri/by-path";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

impl GpuVendor {
    pub fn from_hex(hex: &str) -> Self {
        match hex.trim().to_ascii_lowercase().as_str() {
            "0x10de" => Self::Nvidia,
            "0x1002" => Self::Amd,
            "0x8086" => Self::Intel,
            _ => Self::Other,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Other => "Other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuRole {
    Discrete,
    Integrated,
    Unknown,
}

impl GpuRole {
    pub fn zh_label(&self) -> &'static str {
        match self {
            Self::Discrete => "独显",
            Self::Integrated => "核显",
            Self::Unknown => "显卡",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionDevice {
    pub address: String,
    pub vendor_id: String,
    pub device_id: String,
    pub class_hex: String,
    pub driver: Option<String>,
    pub name: String,
    pub is_same_slot: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuProcessUser {
    pub pid: u32,
    pub comm: String,
    pub nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuDevice {
    pub address: String,
    pub vendor: GpuVendor,
    pub vendor_id: String,
    pub device_id: String,
    pub class_hex: String,
    pub name: String,
    pub role: GpuRole,
    pub boot_vga: bool,
    pub driver: Option<String>,
    pub iommu_group: Option<u32>,
    pub iommu_group_clean: bool,
    pub companions: Vec<CompanionDevice>,
    pub group_other_devices: Vec<CompanionDevice>,
    pub drm_card: Option<String>,
    pub drm_render: Option<String>,
    pub users: Vec<GpuProcessUser>,
}

impl GpuDevice {
    pub fn is_vfio(&self) -> bool {
        self.driver.as_deref() == Some("vfio-pci")
    }

    pub fn driver_display(&self) -> &str {
        self.driver.as_deref().unwrap_or("未绑定")
    }
}

pub fn discover_gpus() -> Vec<GpuDevice> {
    let entries = match fs::read_dir(SYS_PCI_DEVICES) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };

    let lspci_names = load_lspci_names();
    let dri_map = load_dri_by_path();

    let mut addresses: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    addresses.sort();

    let mut gpus = Vec::new();
    for addr in addresses {
        let dev_path = Path::new(SYS_PCI_DEVICES).join(&addr);
        let class_hex = match read_trimmed(dev_path.join("class")) {
            Some(c) => c,
            None => continue,
        };
        if !is_display_class(&class_hex) {
            continue;
        }

        let vendor_id = read_trimmed(dev_path.join("vendor")).unwrap_or_default();
        let device_id = read_trimmed(dev_path.join("device")).unwrap_or_default();
        let vendor = GpuVendor::from_hex(&vendor_id);
        let boot_vga = read_trimmed(dev_path.join("boot_vga")).as_deref() == Some("1");
        let driver = read_symlink_basename(dev_path.join("driver"));
        let iommu_group = read_symlink_basename(dev_path.join("iommu_group"))
            .and_then(|s| s.parse::<u32>().ok());

        let name = lspci_names
            .get(&addr)
            .cloned()
            .unwrap_or_else(|| format!("{} GPU [{}:{}]", vendor.label(), strip_0x(&vendor_id), strip_0x(&device_id)));

        let slot_prefix = pci_slot_prefix(&addr);
        let mut companions = Vec::new();
        let mut group_other_devices = Vec::new();

        if let Some(group_id) = iommu_group {
            for peer_addr in list_iommu_group_devices(group_id) {
                if peer_addr == addr {
                    continue;
                }
                let peer_path = Path::new(SYS_PCI_DEVICES).join(&peer_addr);
                let p_class = read_trimmed(peer_path.join("class")).unwrap_or_default();
                let p_vendor = read_trimmed(peer_path.join("vendor")).unwrap_or_default();
                let p_device = read_trimmed(peer_path.join("device")).unwrap_or_default();
                let p_driver = read_symlink_basename(peer_path.join("driver"));
                let p_name = lspci_names
                    .get(&peer_addr)
                    .cloned()
                    .unwrap_or_else(|| format!("PCI {}", peer_addr));

                let same_slot = pci_slot_prefix(&peer_addr) == slot_prefix;
                let info = CompanionDevice {
                    address: peer_addr,
                    vendor_id: p_vendor,
                    device_id: p_device,
                    class_hex: p_class.clone(),
                    driver: p_driver,
                    name: p_name,
                    is_same_slot: same_slot,
                };

                if same_slot {
                    companions.push(info);
                } else if !is_pci_bridge_class(&p_class) {
                    group_other_devices.push(info);
                }
            }
        }

        let iommu_group_clean = iommu_group.is_some() && group_other_devices.is_empty();
        let (drm_card, drm_render) = dri_map.get(&addr).cloned().unwrap_or((None, None));
        let role = classify_gpu_role(vendor, &addr, &name, boot_vga);

        gpus.push(GpuDevice {
            address: addr,
            vendor,
            vendor_id,
            device_id,
            class_hex,
            name,
            role,
            boot_vga,
            driver,
            iommu_group,
            iommu_group_clean,
            companions,
            group_other_devices,
            drm_card,
            drm_render,
            users: Vec::new(),
        });
    }

    // 二次启发式：如果同时存在 NVIDIA 独显和未明确分类的 AMD/Intel，后者倾向归为核显
    let has_discrete = gpus.iter().any(|g| g.role == GpuRole::Discrete);
    if has_discrete {
        for g in &mut gpus {
            if g.role == GpuRole::Unknown && matches!(g.vendor, GpuVendor::Amd | GpuVendor::Intel) {
                g.role = GpuRole::Integrated;
            }
        }
    }

    // 排序：独显在前，核显在后，再按 PCI 地址排序
    gpus.sort_by(|a, b| {
        let rank = |r: GpuRole| match r {
            GpuRole::Discrete => 0,
            GpuRole::Unknown => 1,
            GpuRole::Integrated => 2,
        };
        rank(a.role)
            .cmp(&rank(b.role))
            .then_with(|| a.address.cmp(&b.address))
    });

    gpus
}

fn is_display_class(class_hex: &str) -> bool {
    let lower = class_hex.trim().to_ascii_lowercase();
    lower.starts_with("0x0300") || lower.starts_with("0x0302") || lower.starts_with("0x0380")
}

fn is_pci_bridge_class(class_hex: &str) -> bool {
    class_hex.trim().to_ascii_lowercase().starts_with("0x0604")
}

fn pci_slot_prefix(addr: &str) -> &str {
    addr.rsplit_once('.').map(|(slot, _)| slot).unwrap_or(addr)
}

fn strip_0x(s: &str) -> &str {
    s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s)
}

fn classify_gpu_role(vendor: GpuVendor, addr: &str, name: &str, _boot_vga: bool) -> GpuRole {
    let lower = name.to_ascii_lowercase();
    match vendor {
        GpuVendor::Nvidia => GpuRole::Discrete,
        GpuVendor::Intel => {
            if addr.ends_with(":00:02.0")
                || lower.contains("uhd")
                || lower.contains("iris")
                || lower.contains("hd graphics")
            {
                GpuRole::Integrated
            } else if lower.contains("arc") {
                GpuRole::Discrete
            } else {
                GpuRole::Unknown
            }
        }
        GpuVendor::Amd => {
            const IGPU_HINTS: &[&str] = &[
                "610m",
                "660m",
                "680m",
                "740m",
                "760m",
                "780m",
                "880m",
                "890m",
                "granite ridge",
                "raphael",
                "phoenix",
                "renoir",
                "cezanne",
                "rembrandt",
                "strix",
                "hawk point",
                "radeon graphics",
                "vega",
            ];
            if IGPU_HINTS.iter().any(|h| lower.contains(h)) {
                GpuRole::Integrated
            } else if lower.contains("rx ") || lower.contains("radeon pro") || lower.contains("navi") {
                GpuRole::Discrete
            } else {
                GpuRole::Unknown
            }
        }
        GpuVendor::Other => GpuRole::Unknown,
    }
}

fn list_iommu_group_devices(group_id: u32) -> Vec<String> {
    let dir = Path::new(SYS_IOMMU_GROUPS)
        .join(group_id.to_string())
        .join("devices");
    let mut devs: Vec<String> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    devs.sort();
    devs
}

fn load_lspci_names() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let out = match Command::new("lspci").args(["-D"]).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return map,
    };
    for line in out.lines() {
        let Some((addr, rest)) = line.split_once(' ') else {
            continue;
        };
        let friendly = rest
            .split_once(": ")
            .map(|(_, desc)| desc.trim())
            .unwrap_or(rest.trim());
        let friendly = friendly
            .rsplit_once(" (rev ")
            .map(|(head, _)| head.trim())
            .unwrap_or(friendly);
        map.insert(addr.trim().to_string(), friendly.to_string());
    }
    map
}

fn load_dri_by_path() -> BTreeMap<String, (Option<String>, Option<String>)> {
    let mut map: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    let Ok(rd) = fs::read_dir(DEV_DRI_BY_PATH) else {
        return map;
    };
    for entry in rd.flatten() {
        let Ok(fname) = entry.file_name().into_string() else {
            continue;
        };
        let Some(rest) = fname.strip_prefix("pci-") else {
            continue;
        };
        let resolved = fs::canonicalize(entry.path())
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok());
        let Some(dev_node) = resolved else {
            continue;
        };
        if let Some(addr) = rest.strip_suffix("-card") {
            map.entry(addr.to_string()).or_default().0 = Some(dev_node);
        } else if let Some(addr) = rest.strip_suffix("-render") {
            map.entry(addr.to_string()).or_default().1 = Some(dev_node);
        }
    }
    map
}

fn read_trimmed(path: PathBuf) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_symlink_basename(path: PathBuf) -> Option<String> {
    fs::read_link(path)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_roles() {
        assert_eq!(
            classify_gpu_role(
                GpuVendor::Nvidia,
                "0000:01:00.0",
                "NVIDIA Corporation GB203 [GeForce RTX 5080]",
                false
            ),
            GpuRole::Discrete
        );
        assert_eq!(
            classify_gpu_role(
                GpuVendor::Amd,
                "0000:10:00.0",
                "Advanced Micro Devices, Inc. [AMD/ATI] Granite Ridge [Radeon 610M]",
                true
            ),
            GpuRole::Integrated
        );
        assert_eq!(
            classify_gpu_role(
                GpuVendor::Intel,
                "0000:00:02.0",
                "Intel Corporation Alder Lake-P GT2 [Iris Xe Graphics]",
                true
            ),
            GpuRole::Integrated
        );
    }
}
