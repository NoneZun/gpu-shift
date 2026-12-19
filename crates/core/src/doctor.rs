use crate::SystemSnapshot;
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub id: &'static str,
    pub title: String,
    pub status: CheckStatus,
    pub detail: String,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<CheckItem>,
    pub pass_count: usize,
    pub warn_count: usize,
    pub fail_count: usize,
}

pub fn run_doctor(snap: &SystemSnapshot) -> DoctorReport {
    let mut checks = Vec::new();

    // 1. IOMMU 是否开启
    let iommu_groups_count = fs::read_dir("/sys/kernel/iommu_groups")
        .map(|rd| rd.count())
        .unwrap_or(0);
    if iommu_groups_count > 0 {
        checks.push(CheckItem {
            id: "iommu",
            title: "内核 IOMMU".into(),
            status: CheckStatus::Pass,
            detail: format!("已启用（检测到 {iommu_groups_count} 个 IOMMU 分组）"),
            hint: None,
        });
    } else {
        checks.push(CheckItem {
            id: "iommu",
            title: "内核 IOMMU".into(),
            status: CheckStatus::Fail,
            detail: "未检测到 IOMMU 分组".into(),
            hint: Some("请在 BIOS 开启 VT-d / AMD-Vi，并在内核启动参数加入 intel_iommu=on 或 amd_iommu=on iommu=pt".into()),
        });
    }

    // 2. GPU 数量与分组隔离
    if snap.gpus.is_empty() {
        checks.push(CheckItem {
            id: "gpus",
            title: "显卡探测".into(),
            status: CheckStatus::Fail,
            detail: "未探测到任何 PCI 显示控制器".into(),
            hint: Some("请检查 /sys/bus/pci/devices 权限或硬件状态".into()),
        });
    } else {
        let count = snap.gpus.len();
        let status = if count >= 2 {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        };
        let hint = if count < 2 {
            Some("当前仅检测到 1 张显卡；直通时会失去宿主机图形界面（单卡直通模式）".into())
        } else {
            None
        };
        checks.push(CheckItem {
            id: "gpus",
            title: "显卡探测".into(),
            status,
            detail: format!("共探测到 {count} 张显卡"),
            hint,
        });

        for gpu in &snap.gpus {
            let (st, detail, hint) = match gpu.iommu_group {
                None => (
                    CheckStatus::Fail,
                    format!("{} ({}) 无 IOMMU 分组", gpu.name, gpu.address),
                    Some("需先开启内核 IOMMU".into()),
                ),
                Some(g) if gpu.iommu_group_clean => (
                    CheckStatus::Pass,
                    format!(
                        "Group {g} 隔离干净 — {} ({}, 同槽附属 {} 个)",
                        gpu.name,
                        gpu.address,
                        gpu.companions.len()
                    ),
                    None,
                ),
                Some(g) => (
                    CheckStatus::Warn,
                    format!(
                        "Group {g} 含 {} 个无关设备 — {} ({})",
                        gpu.group_other_devices.len(),
                        gpu.name,
                        gpu.address
                    ),
                    Some("直通该卡可能需要调整 PCIe 插槽或启用 ACS override 补丁".into()),
                ),
            };
            checks.push(CheckItem {
                id: "iommu_isolation",
                title: format!("IOMMU 隔离 [{}]", gpu.address),
                status: st,
                detail,
                hint,
            });
        }
    }

    // 3. vfio-pci 模块
    let vfio_loaded = Path::new("/sys/module/vfio_pci").exists();
    let vfio_available = vfio_loaded
        || Command::new("modinfo")
            .arg("vfio-pci")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if vfio_available {
        checks.push(CheckItem {
            id: "vfio_pci",
            title: "vfio-pci 内核模块".into(),
            status: CheckStatus::Pass,
            detail: if vfio_loaded {
                "已加载".into()
            } else {
                "可用（尚未加载，切换时按需 modprobe）".into()
            },
            hint: None,
        });
    } else {
        checks.push(CheckItem {
            id: "vfio_pci",
            title: "vfio-pci 内核模块".into(),
            status: CheckStatus::Fail,
            detail: "未找到 vfio-pci 模块".into(),
            hint: Some("请确认当前 Linux 内核已编译 CONFIG_VFIO_PCI".into()),
        });
    }

    // 4. libvirt / virsh
    if snap.vms.virsh_available {
        let vm_names: Vec<&str> = snap.vms.vms.iter().map(|v| v.name.as_str()).collect();
        checks.push(CheckItem {
            id: "libvirt",
            title: "libvirt / virsh".into(),
            status: if vm_names.is_empty() {
                CheckStatus::Warn
            } else {
                CheckStatus::Pass
            },
            detail: if vm_names.is_empty() {
                "virsh 可用，但未发现已定义的虚拟机".into()
            } else {
                format!("发现 {} 台虚拟机: {}", vm_names.len(), vm_names.join(", "))
            },
            hint: if vm_names.is_empty() {
                Some("可通过 virt-manager 创建虚拟机，或仅使用单纯踢出/移交显卡功能".into())
            } else {
                None
            },
        });
    } else {
        checks.push(CheckItem {
            id: "libvirt",
            title: "libvirt / virsh".into(),
            status: CheckStatus::Warn,
            detail: snap
                .vms
                .virsh_error
                .clone()
                .unwrap_or_else(|| "virsh 不可用".into()),
            hint: Some("如需联动启停虚拟机，请安装 libvirt 并将当前用户加入 libvirt 组".into()),
        });
    }

    // 5. KVMFR / Looking Glass
    checks.push(CheckItem {
        id: "kvmfr",
        title: "KVMFR 共享显存".into(),
        status: if snap.vms.kvmfr_exists {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        },
        detail: if snap.vms.kvmfr_exists {
            "/dev/kvmfr0 已就绪".into()
        } else {
            "未检测到 /dev/kvmfr0".into()
        },
        hint: if snap.vms.kvmfr_exists {
            None
        } else {
            Some("若使用显示器直连虚拟机可忽略；如需 Looking Glass 无缝画面请安装 kvmfr 模块".into())
        },
    });

    // 6. 桌面合成器适配
    checks.push(CheckItem {
        id: "compositor",
        title: "桌面合成器".into(),
        status: if snap.compositor.native_adapter_supported {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        },
        detail: format!(
            "{}{}",
            snap.compositor.kind.label(),
            snap.compositor
                .live_render_node
                .as_deref()
                .map(|n| format!("（当前渲染节点 {n}）"))
                .unwrap_or_default()
        ),
        hint: if snap.compositor.native_adapter_supported {
            None
        } else {
            Some("将使用通用模式（仅切换内核驱动与 VFIO，不自动改写合成器配置）".into())
        },
    });

    let pass_count = checks.iter().filter(|c| c.status == CheckStatus::Pass).count();
    let warn_count = checks.iter().filter(|c| c.status == CheckStatus::Warn).count();
    let fail_count = checks.iter().filter(|c| c.status == CheckStatus::Fail).count();

    DoctorReport {
        checks,
        pass_count,
        warn_count,
        fail_count,
    }
}
