use crate::compositor::CompositorKind;
use crate::config::AppConfig;
use crate::pci::{GpuDevice, GpuVendor};
use crate::SystemSnapshot;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_LOG_FILE: &str = "/var/log/gpu-shift.log";
const LOCK_FILE_PRIMARY: &str = "/run/gpu-shift.lock";
const LOCK_FILE_FALLBACK: &str = "/tmp/gpu-shift.lock";

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShiftAction {
    DetachGpu {
        pci_addr: String,
        start_vm: Option<String>,
        launch_lg: bool,
    },
    AttachGpu {
        pci_addr: String,
        stop_vm: Option<String>,
        force_vm_destroy: bool,
    },
    StartVm {
        vm_name: String,
        launch_lg: bool,
    },
    StopVm {
        vm_name: String,
        force: bool,
    },
    LaunchLookingGlass,
    BootReset,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlanStep {
    SwitchCompositor {
        compositor: CompositorKind,
        render_gpu: String,
        ignore_gpu: Option<String>,
        description: String,
    },
    RestoreCompositorDefault {
        compositor: CompositorKind,
        description: String,
    },
    BootResetCompositorFiles {
        compositor: CompositorKind,
        sentinel_path: String,
        description: String,
    },
    Noop {
        description: String,
    },
    StopVm {
        vm_name: String,
        force: bool,
        description: String,
    },
    StopGpuUsers {
        pci_addr: String,
        pids: Vec<u32>,
        description: String,
    },
    UnbindDriver {
        pci_addr: String,
        driver: String,
        description: String,
    },
    UnloadKernelModules {
        modules: Vec<String>,
        description: String,
    },
    BindVfio {
        pci_addr: String,
        description: String,
    },
    AttachHostdev {
        vm_name: String,
        pci_addrs: Vec<String>,
        description: String,
    },
    DetachHostdev {
        vm_name: String,
        pci_addrs: Vec<String>,
        description: String,
    },
    RestoreHostDriver {
        pci_addr: String,
        modules: Vec<String>,
        description: String,
    },
    StartVm {
        vm_name: String,
        description: String,
    },
    LaunchLookingGlass {
        description: String,
    },
}

impl PlanStep {
    pub fn description(&self) -> &str {
        match self {
            Self::SwitchCompositor { description, .. }
            | Self::RestoreCompositorDefault { description, .. }
            | Self::BootResetCompositorFiles { description, .. }
            | Self::Noop { description }
            | Self::StopVm { description, .. }
            | Self::StopGpuUsers { description, .. }
            | Self::UnbindDriver { description, .. }
            | Self::UnloadKernelModules { description, .. }
            | Self::BindVfio { description, .. }
            | Self::AttachHostdev { description, .. }
            | Self::DetachHostdev { description, .. }
            | Self::RestoreHostDriver { description, .. }
            | Self::StartVm { description, .. }
            | Self::LaunchLookingGlass { description } => description,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionPlan {
    pub summary: String,
    pub requires_root: bool,
    pub should_detach_systemd: bool,
    pub warnings: Vec<String>,
    pub steps: Vec<PlanStep>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionOutcome {
    pub ok: bool,
    pub dry_run: bool,
    pub detached: bool,
    pub logs: Vec<String>,
}

pub fn build_plan(
    snap: &SystemSnapshot,
    cfg: &AppConfig,
    action: &ShiftAction,
) -> Result<ExecutionPlan, String> {
    match action {
        ShiftAction::DetachGpu {
            pci_addr,
            start_vm,
            launch_lg,
        } => build_detach_plan(snap, cfg, pci_addr, start_vm.as_deref(), *launch_lg),
        ShiftAction::AttachGpu {
            pci_addr,
            stop_vm,
            force_vm_destroy,
        } => build_attach_plan(snap, cfg, pci_addr, stop_vm.as_deref(), *force_vm_destroy),
        ShiftAction::StartVm { vm_name, launch_lg } => {
            let mut steps = vec![PlanStep::StartVm {
                vm_name: vm_name.clone(),
                description: format!("启动虚拟机 {vm_name}"),
            }];
            if *launch_lg {
                steps.push(PlanStep::LaunchLookingGlass {
                    description: "启动 Looking Glass 客户端".into(),
                });
            }
            Ok(ExecutionPlan {
                summary: format!(
                    "启动虚拟机 {vm_name}{}",
                    if *launch_lg { " + Looking Glass" } else { "" }
                ),
                requires_root: false,
                should_detach_systemd: false,
                warnings: Vec::new(),
                steps,
            })
        }
        ShiftAction::StopVm { vm_name, force } => {
            let warnings = if *force {
                vec!["强制断电销毁虚拟机可能导致未保存的数据丢失".into()]
            } else {
                Vec::new()
            };
            Ok(ExecutionPlan {
                summary: if *force {
                    format!("仅强制断电关闭虚拟机 {vm_name}（保持当前显卡状态）")
                } else {
                    format!("仅关闭虚拟机 {vm_name}（保持当前显卡状态）")
                },
                requires_root: false,
                should_detach_systemd: false,
                warnings,
                steps: vec![PlanStep::StopVm {
                    vm_name: vm_name.clone(),
                    force: *force,
                    description: if *force {
                        format!("强制断电销毁虚拟机 {vm_name}")
                    } else {
                        format!("优雅关闭虚拟机 {vm_name}")
                    },
                }],
            })
        }
        ShiftAction::LaunchLookingGlass => Ok(ExecutionPlan {
            summary: "启动 / 重启 Looking Glass 画面".into(),
            requires_root: false,
            should_detach_systemd: false,
            warnings: if snap.vms.kvmfr_exists {
                Vec::new()
            } else {
                vec!["未检测到 /dev/kvmfr0，Looking Glass 可能无法连接共享显存".into()]
            },
            steps: vec![PlanStep::LaunchLookingGlass {
                description: "拉起 Looking Glass 客户端".into(),
            }],
        }),
        ShiftAction::BootReset => build_boot_reset_plan(snap, cfg),
    }
}

fn boot_reset_sentinel_path() -> String {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.is_empty() {
            return format!("{rt}/gpu-shift-boot-reset.done");
        }
    }
    "/tmp/gpu-shift-boot-reset.done".to_string()
}

fn has_active_lock() -> bool {
    for candidate in [LOCK_FILE_PRIMARY, LOCK_FILE_FALLBACK] {
        if let Ok(pid_str) = fs::read_to_string(candidate) {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                if Path::new(&format!("/proc/{pid}")).exists() {
                    return true;
                }
            }
        }
    }
    false
}

fn build_boot_reset_plan(snap: &SystemSnapshot, cfg: &AppConfig) -> Result<ExecutionPlan, String> {
    let sentinel = boot_reset_sentinel_path();

    // 保底 1：同一次开机仅执行一次，避免正常热切重启合成器时被误重置
    if Path::new(&sentinel).exists() {
        return Ok(ExecutionPlan {
            summary: "开机双显重置（本次开机已执行，自动跳过）".into(),
            requires_root: false,
            should_detach_systemd: false,
            warnings: Vec::new(),
            steps: vec![PlanStep::Noop {
                description: format!("检测到本次开机哨兵 {sentinel}，跳过重复重置"),
            }],
        });
    }

    // 保底 2：若当前有切换锁或任意显卡已绑在 vfio-pci，跳过重置
    if has_active_lock() {
        return Ok(ExecutionPlan {
            summary: "开机双显重置（检测到活跃切换任务，自动跳过）".into(),
            requires_root: false,
            should_detach_systemd: false,
            warnings: Vec::new(),
            steps: vec![PlanStep::Noop {
                description: "检测到活跃的 gpu-shift 锁文件，跳过重置".into(),
            }],
        });
    }
    if let Some(vfio_gpu) = snap.gpus.iter().find(|g| g.is_vfio()) {
        return Ok(ExecutionPlan {
            summary: "开机双显重置（检测到显卡正处于 VFIO 状态，自动跳过）".into(),
            requires_root: false,
            should_detach_systemd: false,
            warnings: Vec::new(),
            steps: vec![PlanStep::Noop {
                description: format!(
                    "检测到 {} ({}) 绑定在 vfio-pci，跳过重置",
                    vfio_gpu.name, vfio_gpu.address
                ),
            }],
        });
    }

    Ok(ExecutionPlan {
        summary: "开机自动恢复桌面合成器默认双显配置".into(),
        requires_root: false,
        should_detach_systemd: false,
        warnings: Vec::new(),
        steps: vec![PlanStep::BootResetCompositorFiles {
            compositor: cfg.compositor,
            sentinel_path: sentinel.clone(),
            description: format!(
                "清除 {} 的直通覆盖配置（不重启合成器）并写入本次开机哨兵 {sentinel}",
                cfg.compositor.label()
            ),
        }],
    })
}

fn find_gpu<'a>(snap: &'a SystemSnapshot, pci_addr: &str) -> Result<&'a GpuDevice, String> {
    snap.gpus
        .iter()
        .find(|g| g.address == pci_addr || g.address.ends_with(pci_addr))
        .ok_or_else(|| format!("未找到 PCI 设备 {pci_addr}"))
}

fn gpu_and_companion_addrs(gpu: &GpuDevice) -> Vec<String> {
    let mut addrs = vec![gpu.address.clone()];
    for c in &gpu.companions {
        addrs.push(c.address.clone());
    }
    addrs
}

fn build_detach_plan(
    snap: &SystemSnapshot,
    cfg: &AppConfig,
    pci_addr: &str,
    start_vm: Option<&str>,
    launch_lg: bool,
) -> Result<ExecutionPlan, String> {
    let gpu = find_gpu(snap, pci_addr)?;
    let mut steps = Vec::new();
    let mut warnings = Vec::new();

    if !gpu.iommu_group_clean {
        warnings.push(format!(
            "{} 的 IOMMU 分组不干净（含 {} 个无关设备），直通可能失败",
            gpu.address,
            gpu.group_other_devices.len()
        ));
    }

    // 优先使用设置中指定的宿主机显卡（只要不是本次要踢出的卡）
    let fallback_host = cfg
        .host_gpu
        .as_deref()
        .filter(|h| *h != gpu.address)
        .and_then(|h| snap.gpus.iter().find(|g| g.address == h && !g.is_vfio()))
        .or_else(|| {
            snap.gpus
                .iter()
                .find(|g| g.address != gpu.address && !g.is_vfio())
        });

    let mut touches_compositor = false;
    if let Some(host) = fallback_host {
        if cfg.compositor.has_native_adapter() {
            touches_compositor = true;
            steps.push(PlanStep::SwitchCompositor {
                compositor: cfg.compositor,
                render_gpu: host.address.clone(),
                ignore_gpu: Some(gpu.address.clone()),
                description: format!(
                    "将 {} 渲染切换至 {} ({}) 并忽略 {}",
                    cfg.compositor.label(),
                    host.name,
                    host.address,
                    gpu.address
                ),
            });
        } else {
            warnings.push(format!(
                "合成器 {} 将使用通用模式，不自动改写桌面配置",
                cfg.compositor.label()
            ));
        }
    } else {
        warnings.push("未检测到其他可用宿主机显卡，将进入单卡直通流程（宿主机桌面会退出）".into());
    }

    let pids: Vec<u32> = gpu.users.iter().map(|u| u.pid).collect();
    steps.push(PlanStep::StopGpuUsers {
        pci_addr: gpu.address.clone(),
        pids,
        description: format!(
            "清理占用 {} 的进程（当前检测到 {} 个，SIGTERM -> SIGKILL）",
            gpu.address,
            gpu.users.len()
        ),
    });

    if let Some(drv) = &gpu.driver {
        if drv != "vfio-pci" {
            steps.push(PlanStep::UnbindDriver {
                pci_addr: gpu.address.clone(),
                driver: drv.clone(),
                description: format!("解绑 {} 的当前驱动 ({drv})", gpu.address),
            });
        }
    }
    for comp in &gpu.companions {
        if let Some(drv) = &comp.driver {
            if drv != "vfio-pci" {
                steps.push(PlanStep::UnbindDriver {
                    pci_addr: comp.address.clone(),
                    driver: drv.clone(),
                    description: format!("解绑同槽附属设备 {} ({drv})", comp.address),
                });
            }
        }
    }

    if gpu.driver.as_deref() == Some("nvidia") || gpu.vendor == GpuVendor::Nvidia {
        let modules = vec![
            "nvidia_drm".into(),
            "nvidia_modeset".into(),
            "nvidia_uvm".into(),
            "nvidia".into(),
        ];
        steps.push(PlanStep::UnloadKernelModules {
            modules: modules.clone(),
            description: format!("卸载 NVIDIA 内核模块 ({})", modules.join(", ")),
        });
    }

    steps.push(PlanStep::BindVfio {
        pci_addr: gpu.address.clone(),
        description: format!("将 {} 绑定到 vfio-pci", gpu.address),
    });
    for comp in &gpu.companions {
        steps.push(PlanStep::BindVfio {
            pci_addr: comp.address.clone(),
            description: format!("将同槽附属 {} 绑定到 vfio-pci", comp.address),
        });
    }

    if let Some(vm) = start_vm {
        if cfg.auto_manage_hostdev {
            let addrs = gpu_and_companion_addrs(gpu);
            steps.push(PlanStep::AttachHostdev {
                vm_name: vm.to_string(),
                pci_addrs: addrs.clone(),
                description: format!(
                    "确保虚拟机 {vm} 已挂载 PCI hostdev ({})",
                    addrs.join(", ")
                ),
            });
        }
        steps.push(PlanStep::StartVm {
            vm_name: vm.to_string(),
            description: format!("启动虚拟机 {vm}"),
        });
        if launch_lg {
            steps.push(PlanStep::LaunchLookingGlass {
                description: "拉起 Looking Glass 客户端".into(),
            });
        }
    }

    Ok(ExecutionPlan {
        summary: format!(
            "将 {} ({}) 移交至 vfio-pci{}",
            gpu.name,
            gpu.address,
            start_vm
                .map(|v| format!(" 并启动 {v}"))
                .unwrap_or_default()
        ),
        requires_root: true,
        should_detach_systemd: touches_compositor && cfg.detach_via_systemd,
        warnings,
        steps,
    })
}

fn build_attach_plan(
    snap: &SystemSnapshot,
    cfg: &AppConfig,
    pci_addr: &str,
    stop_vm: Option<&str>,
    force_vm_destroy: bool,
) -> Result<ExecutionPlan, String> {
    let gpu = find_gpu(snap, pci_addr)?;
    let mut steps = Vec::new();
    let warnings = if force_vm_destroy {
        vec!["强制断电销毁虚拟机可能导致未保存的数据丢失".into()]
    } else {
        Vec::new()
    };

    if let Some(vm) = stop_vm {
        steps.push(PlanStep::StopVm {
            vm_name: vm.to_string(),
            force: force_vm_destroy,
            description: if force_vm_destroy {
                format!("强制断电销毁虚拟机 {vm}")
            } else {
                format!("优雅关闭虚拟机 {vm}")
            },
        });
        if cfg.auto_manage_hostdev {
            let addrs = gpu_and_companion_addrs(gpu);
            steps.push(PlanStep::DetachHostdev {
                vm_name: vm.to_string(),
                pci_addrs: addrs.clone(),
                description: format!(
                    "从虚拟机 {vm} 摘除 PCI hostdev ({})",
                    addrs.join(", ")
                ),
            });
        }
    }

    steps.push(PlanStep::UnbindDriver {
        pci_addr: gpu.address.clone(),
        driver: "vfio-pci".into(),
        description: format!("从 vfio-pci 解绑 {} 并清除 driver_override", gpu.address),
    });
    for comp in &gpu.companions {
        steps.push(PlanStep::UnbindDriver {
            pci_addr: comp.address.clone(),
            driver: "vfio-pci".into(),
            description: format!("从 vfio-pci 解绑同槽附属 {}", comp.address),
        });
    }

    let host_modules = match gpu.vendor {
        GpuVendor::Nvidia => vec![
            "nvidia".into(),
            "nvidia_uvm".into(),
            "nvidia_modeset".into(),
            "nvidia_drm".into(),
        ],
        GpuVendor::Amd => vec!["amdgpu".into()],
        GpuVendor::Intel => vec!["i915".into()],
        GpuVendor::Other => Vec::new(),
    };
    steps.push(PlanStep::RestoreHostDriver {
        pci_addr: gpu.address.clone(),
        modules: host_modules.clone(),
        description: format!(
            "恢复 {} 宿主机驱动（触发 drivers_probe{}）",
            gpu.address,
            if host_modules.is_empty() {
                String::new()
            } else {
                format!("，加载 {}", host_modules.join(", "))
            }
        ),
    });

    if cfg.compositor.has_native_adapter() {
        steps.push(PlanStep::RestoreCompositorDefault {
            compositor: cfg.compositor,
            description: format!("恢复 {} 默认双显配置并重启合成器", cfg.compositor.label()),
        });
    }

    Ok(ExecutionPlan {
        summary: format!("恢复 {} ({}) 到宿主机", gpu.name, gpu.address),
        requires_root: true,
        should_detach_systemd: cfg.compositor.has_native_adapter() && cfg.detach_via_systemd,
        warnings,
        steps,
    })
}

#[derive(Debug, Clone)]
struct DesktopUserEnv {
    user: String,
    uid: String,
    home: String,
    runtime_dir: String,
    wayland_display: Option<String>,
}

fn resolve_desktop_user() -> DesktopUserEnv {
    let user = std::env::var("GPU_SHIFT_USER")
        .or_else(|_| std::env::var("SUDO_USER"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "root".into());

    let uid = std::env::var("GPU_SHIFT_UID").unwrap_or_else(|_| {
        Command::new("id")
            .args(["-u", &user])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "1000".into())
    });

    let home = std::env::var("GPU_SHIFT_HOME").unwrap_or_else(|_| {
        if user == "root" {
            "/root".into()
        } else {
            Command::new("getent")
                .args(["passwd", &user])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .split(':')
                        .nth(5)
                        .map(|s| s.trim().to_string())
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("/home/{user}"))
        }
    });

    let runtime_dir = std::env::var("GPU_SHIFT_RUNTIME_DIR")
        .or_else(|_| std::env::var("XDG_RUNTIME_DIR"))
        .unwrap_or_else(|_| format!("/run/user/{uid}"));

    let wayland_display = std::env::var("GPU_SHIFT_WAYLAND_DISPLAY")
        .or_else(|_| std::env::var("WAYLAND_DISPLAY"))
        .ok()
        .filter(|s| !s.is_empty());

    DesktopUserEnv {
        user,
        uid,
        home,
        runtime_dir,
        wayland_display,
    }
}

fn run_as_desktop_user(u: &DesktopUserEnv, bin: &str, args: &[&str]) -> Result<(), String> {
    let bus = format!("unix:path={}/bus", u.runtime_dir);
    let mut env_args: Vec<String> = vec![
        format!("HOME={}", u.home),
        format!("XDG_RUNTIME_DIR={}", u.runtime_dir),
        format!("DBUS_SESSION_BUS_ADDRESS={bus}"),
    ];
    if let Some(wd) = &u.wayland_display {
        env_args.push(format!("WAYLAND_DISPLAY={wd}"));
    }

    let current_uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let mut cmd = if current_uid == "0" && u.user != "root" {
        let mut c = Command::new("runuser");
        c.args(["-u", &u.user, "--", "env"]);
        c.args(&env_args);
        c.arg(bin);
        c
    } else {
        let mut c = Command::new("env");
        c.args(&env_args);
        c.arg(bin);
        c
    };
    cmd.args(args);

    let out = cmd
        .output()
        .map_err(|e| format!("无法以用户 {} 执行 {bin}: {e}", u.user))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(format!(
            "{bin} {} 退出码 {:?}: {}",
            args.join(" "),
            out.status.code(),
            if !stderr.is_empty() { stderr } else { stdout }
        ))
    }
}

/// 通过 systemd-run 把当前可执行文件的子命令投递到独立后台单元，避免重启桌面合成器中断任务。
pub fn spawn_detached_worker(cli_args: &[String]) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let unit = format!("gpu-shift-worker-{ts}");
    let u = resolve_desktop_user();

    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--unit",
        &unit,
        "--collect",
        "--description",
        "gpu-shift detached GPU switch worker",
    ]);
    cmd.arg(format!("--setenv=GPU_SHIFT_USER={}", u.user));
    cmd.arg(format!("--setenv=GPU_SHIFT_UID={}", u.uid));
    cmd.arg(format!("--setenv=GPU_SHIFT_HOME={}", u.home));
    cmd.arg(format!("--setenv=GPU_SHIFT_RUNTIME_DIR={}", u.runtime_dir));
    if let Some(wd) = &u.wayland_display {
        cmd.arg(format!("--setenv=GPU_SHIFT_WAYLAND_DISPLAY={wd}"));
    }
    cmd.arg(&exe);
    cmd.args(cli_args);
    cmd.arg("--worker");

    let out = cmd
        .output()
        .map_err(|e| format!("调用 systemd-run 失败: {e}"))?;
    if out.status.success() {
        Ok(unit)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("systemd-run 脱离启动失败: {stderr}"))
    }
}

struct LockGuard {
    _file: File,
    path: String,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_lock() -> Result<LockGuard, String> {
    for candidate in [LOCK_FILE_PRIMARY, LOCK_FILE_FALLBACK] {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "{}", std::process::id());
                return Ok(LockGuard {
                    _file: f,
                    path: candidate.to_string(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // 检查锁文件内 PID 是否还活着，若已退出则视为陈旧锁
                if let Ok(pid_str) = fs::read_to_string(candidate) {
                    if let Ok(pid) = pid_str.trim().parse::<u32>() {
                        if Path::new(&format!("/proc/{pid}")).exists() {
                            return Err(format!(
                                "另一个 gpu-shift 切换任务正在运行 (PID {pid}，锁文件 {candidate})"
                            ));
                        }
                    }
                }
                let _ = fs::remove_file(candidate);
                if let Ok(mut f) = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(candidate)
                {
                    let _ = writeln!(f, "{}", std::process::id());
                    return Ok(LockGuard {
                        _file: f,
                        path: candidate.to_string(),
                    });
                }
            }
            Err(_) => continue,
        }
    }
    Err("无法创建进程锁文件".into())
}

/// 执行计划。`dry_run = true` 时只输出每一步的详细日志，不做任何系统写入。
pub fn execute_plan(plan: &ExecutionPlan, dry_run: bool, log_file: &str) -> ExecutionOutcome {
    execute_plan_with_progress(plan, dry_run, log_file, |_, _, _| {})
}

/// 执行计划并通过回调实时汇报每一步进度 `(current_step, total_steps, description)`。
pub fn execute_plan_with_progress<F>(
    plan: &ExecutionPlan,
    dry_run: bool,
    log_file: &str,
    mut on_step: F,
) -> ExecutionOutcome
where
    F: FnMut(usize, usize, &str),
{
    let mut logs = Vec::new();
    logs.push(format!("== {} ==", plan.summary));
    if plan.should_detach_systemd {
        logs.push("[INFO] 实际执行时将通过 systemd-run 脱离桌面会话运行，重启合成器不中断".into());
    }
    for warn in &plan.warnings {
        logs.push(format!("[WARN] {warn}"));
    }

    if dry_run {
        for (idx, step) in plan.steps.iter().enumerate() {
            logs.push(format!(
                "[DRY-RUN {}/{}] {}",
                idx + 1,
                plan.steps.len(),
                step.description()
            ));
        }
        logs.push("== 演练完成（未对系统做出任何修改） ==".into());
        return ExecutionOutcome {
            ok: true,
            dry_run: true,
            detached: false,
            logs,
        };
    }

    let _lock = match acquire_lock() {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("[ERROR] {e}");
            append_log_file(log_file, &msg);
            logs.push(msg);
            return ExecutionOutcome {
                ok: false,
                dry_run: false,
                detached: false,
                logs,
            };
        }
    };

    let mut all_ok = true;
    for (idx, step) in plan.steps.iter().enumerate() {
        let header = format!("[{}/{}] {}", idx + 1, plan.steps.len(), step.description());
        on_step(idx + 1, plan.steps.len(), step.description());
        append_log_file(log_file, &header);
        logs.push(header);

        if let Err(err) = run_step(step) {
            let msg = format!("[ERROR] 步骤失败: {err}");
            append_log_file(log_file, &msg);
            logs.push(msg);
            all_ok = false;
            break;
        }
    }

    let end_msg = if all_ok {
        "== 操作完成 (rc=0) ==".to_string()
    } else {
        "== 操作中止 (存在失败步骤) ==".to_string()
    };
    append_log_file(log_file, &end_msg);
    logs.push(end_msg);

    ExecutionOutcome {
        ok: all_ok,
        dry_run: false,
        detached: false,
        logs,
    }
}

pub fn build_hostdev_xml(pci_addr: &str) -> Result<String, String> {
    let parts: Vec<&str> = pci_addr.split(':').collect();
    if parts.len() != 3 {
        return Err(format!("无效的 PCI 地址: {pci_addr}"));
    }
    let domain = parts[0];
    let bus = parts[1];
    let Some((slot, func)) = parts[2].split_once('.') else {
        return Err(format!("无效的 PCI slot.func: {pci_addr}"));
    };
    Ok(format!(
        "<hostdev mode='subsystem' type='pci' managed='yes'>\n  <source>\n    <address domain='0x{domain}' bus='0x{bus}' slot='0x{slot}' function='0x{func}'/>\n  </source>\n</hostdev>\n"
    ))
}

pub fn xml_has_pci_hostdev(xml: &str, pci_addr: &str) -> bool {
    let parts: Vec<&str> = pci_addr.split(':').collect();
    if parts.len() != 3 {
        return false;
    }
    let Some((slot, func)) = parts[2].split_once('.') else {
        return false;
    };
    let domain = parts[0];
    let bus = parts[1];

    let mut rest = xml;
    while let Some(start) = rest.find("<hostdev") {
        let block_rest = &rest[start..];
        let Some(end) = block_rest.find("</hostdev>") else {
            break;
        };
        let block = &block_rest[..end];
        if let Some(src_start) = block.find("<source") {
            if let Some(src_end) = block[src_start..].find("</source>") {
                let source = &block[src_start..src_start + src_end];
                let has_attr = |k: &str, v: &str| {
                    source.contains(&format!("{k}='0x{v}'"))
                        || source.contains(&format!("{k}=\"0x{v}\""))
                };
                if has_attr("domain", domain)
                    && has_attr("bus", bus)
                    && has_attr("slot", slot)
                    && has_attr("function", func)
                {
                    return true;
                }
            }
        }
        rest = &block_rest[end + "</hostdev>".len()..];
    }
    false
}

fn vm_has_hostdev(vm_name: &str, pci_addr: &str) -> bool {
    Command::new("virsh")
        .env("LC_ALL", "C")
        .args(["-c", "qemu:///system", "dumpxml", vm_name])
        .output()
        .map(|o| {
            o.status.success() && xml_has_pci_hostdev(&String::from_utf8_lossy(&o.stdout), pci_addr)
        })
        .unwrap_or(false)
}

fn run_step(step: &PlanStep) -> Result<(), String> {
    match step {
        PlanStep::SwitchCompositor {
            compositor,
            render_gpu,
            ignore_gpu,
            ..
        } => apply_compositor_switch(*compositor, render_gpu, ignore_gpu.as_deref()),
        PlanStep::RestoreCompositorDefault { compositor, .. } => {
            restore_compositor_default(*compositor, true)
        }
        PlanStep::BootResetCompositorFiles {
            compositor,
            sentinel_path,
            ..
        } => {
            restore_compositor_default(*compositor, false)?;
            let _ = fs::write(sentinel_path, "done
");
            Ok(())
        }
        PlanStep::Noop { .. } => Ok(()),
        PlanStep::StopVm { vm_name, force, .. } => {
            let cur_state = Command::new("virsh")
                .env("LC_ALL", "C")
                .args(["-c", "qemu:///system", "domstate", vm_name])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            if cur_state == "shut off" {
                return Ok(());
            }
            let sub = if *force { "destroy" } else { "shutdown" };
            run_cmd("virsh", &["-c", "qemu:///system", sub, vm_name])?;
            if !*force {
                for _ in 0..30 {
                    thread::sleep(Duration::from_secs(1));
                    let out = Command::new("virsh")
                        .env("LC_ALL", "C")
                        .args(["-c", "qemu:///system", "domstate", vm_name])
                        .output()
                        .map_err(|e| e.to_string())?;
                    if String::from_utf8_lossy(&out.stdout).trim() == "shut off" {
                        return Ok(());
                    }
                }
                return Err(format!(
                    "虚拟机 {vm_name} 在 30 秒内未完成优雅关机（可能被锁屏或未响应 ACPI），请改用「强制断电关闭」"
                ));
            }
            Ok(())
        }
        PlanStep::StopGpuUsers { pci_addr, .. } => {
            // 等待合成器重启释放旧卡，再实时重扫占卡进程，避免使用重启前的陈旧 PID
            thread::sleep(Duration::from_secs(2));
            let mut gpus = crate::pci::discover_gpus();
            crate::proc_scan::populate_gpu_users(&mut gpus);
            let live_pids: Vec<u32> = gpus
                .iter()
                .find(|g| g.address == *pci_addr)
                .map(|g| g.users.iter().map(|u| u.pid).collect())
                .unwrap_or_default();
            if live_pids.is_empty() {
                return Ok(());
            }
            for pid in &live_pids {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status();
            }
            thread::sleep(Duration::from_secs(2));
            for pid in &live_pids {
                if Path::new(&format!("/proc/{pid}")).exists() {
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .status();
                }
            }
            Ok(())
        }
        PlanStep::UnbindDriver {
            pci_addr, driver, ..
        } => {
            let unbind_path = format!("/sys/bus/pci/drivers/{driver}/unbind");
            if Path::new(&unbind_path).exists() {
                fs::write(&unbind_path, pci_addr)
                    .map_err(|e| format!("写入 {unbind_path} 失败: {e}"))?;
            }
            if driver == "vfio-pci" {
                let ov = format!("/sys/bus/pci/devices/{pci_addr}/driver_override");
                let _ = fs::write(&ov, "\n");
            }
            Ok(())
        }
        PlanStep::UnloadKernelModules { modules, .. } => {
            for m in modules {
                if Path::new(&format!("/sys/module/{m}")).exists() {
                    run_cmd("modprobe", &["-r", m])?;
                }
            }
            Ok(())
        }
        PlanStep::BindVfio { pci_addr, .. } => {
            run_cmd("modprobe", &["vfio-pci"])?;
            let ov = format!("/sys/bus/pci/devices/{pci_addr}/driver_override");
            fs::write(&ov, "vfio-pci").map_err(|e| format!("写入 {ov} 失败: {e}"))?;
            fs::write("/sys/bus/pci/drivers_probe", pci_addr)
                .map_err(|e| format!("触发 drivers_probe 失败: {e}"))?;
            Ok(())
        }
        PlanStep::AttachHostdev {
            vm_name, pci_addrs, ..
        } => {
            for addr in pci_addrs {
                if vm_has_hostdev(vm_name, addr) {
                    continue;
                }
                let xml = build_hostdev_xml(addr)?;
                let tmp = format!("/tmp/gpu-shift-hostdev-{}.xml", addr.replace([':', '.'], "_"));
                fs::write(&tmp, xml).map_err(|e| e.to_string())?;
                let res = run_cmd(
                    "virsh",
                    &["-c", "qemu:///system", "attach-device", vm_name, &tmp, "--config"],
                );
                let _ = fs::remove_file(&tmp);
                res?;
            }
            Ok(())
        }
        PlanStep::DetachHostdev {
            vm_name, pci_addrs, ..
        } => {
            for addr in pci_addrs {
                if !vm_has_hostdev(vm_name, addr) {
                    continue;
                }
                let xml = build_hostdev_xml(addr)?;
                let tmp = format!("/tmp/gpu-shift-hostdev-{}.xml", addr.replace([':', '.'], "_"));
                fs::write(&tmp, xml).map_err(|e| e.to_string())?;
                let res = run_cmd(
                    "virsh",
                    &["-c", "qemu:///system", "detach-device", vm_name, &tmp, "--config"],
                );
                let _ = fs::remove_file(&tmp);
                res?;
            }
            Ok(())
        }
        PlanStep::RestoreHostDriver {
            pci_addr, modules, ..
        } => {
            for m in modules {
                let _ = run_cmd("modprobe", &[m]);
            }
            let ov = format!("/sys/bus/pci/devices/{pci_addr}/driver_override");
            let _ = fs::write(&ov, "\n");
            fs::write("/sys/bus/pci/drivers_probe", pci_addr)
                .map_err(|e| format!("触发 drivers_probe 失败: {e}"))?;
            Ok(())
        }
        PlanStep::StartVm { vm_name, .. } => {
            run_cmd("virsh", &["-c", "qemu:///system", "start", vm_name])
        }
        PlanStep::LaunchLookingGlass { .. } => {
            let u = resolve_desktop_user();
            if run_as_desktop_user(&u, "systemctl", &["--user", "restart", "looking-glass"]).is_ok() {
                return Ok(());
            }
            let _ = run_as_desktop_user(
                &u,
                "systemctl",
                &["--user", "stop", "gpu-shift-looking-glass"],
            );
            if run_as_desktop_user(
                &u,
                "systemd-run",
                &[
                    "--user",
                    "--collect",
                    "--unit=gpu-shift-looking-glass",
                    "--description=gpu-shift Looking Glass client",
                    "looking-glass-client",
                ],
            )
            .is_ok()
            {
                return Ok(());
            }
            run_as_desktop_user(&u, "sh", &["-c", "nohup looking-glass-client >/dev/null 2>&1 &"])
        }
    }
}

fn write_user_file(u: &DesktopUserEnv, path: &str, body: &str) -> Result<(), String> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, body).map_err(|e| e.to_string())?;
    if u.user != "root" {
        let _ = Command::new("chown")
            .args([&format!("{}:{}", u.user, u.user), path])
            .status();
    }
    Ok(())
}

fn apply_compositor_switch(
    kind: CompositorKind,
    render_gpu: &str,
    ignore_gpu: Option<&str>,
) -> Result<(), String> {
    let u = resolve_desktop_user();
    let home = &u.home;
    match kind {
        CompositorKind::Niri => {
            let dropin = format!("{home}/.config/niri/gpu-shift.kdl");
            let mut body = format!(
                "// Managed by gpu-shift\ndebug {{\n    render-drm-device \"/dev/dri/by-path/pci-{render_gpu}-render\"\n"
            );
            if let Some(ign) = ignore_gpu {
                body.push_str(&format!(
                    "    ignore-drm-device \"/dev/dri/by-path/pci-{ign}-render\"\n    ignore-drm-device \"/dev/dri/by-path/pci-{ign}-card\"\n"
                ));
            }
            body.push_str("}\n");
            write_user_file(&u, &dropin, &body)?;
            run_as_desktop_user(&u, "niri", &["validate"])?;
            run_as_desktop_user(&u, "systemctl", &["--user", "restart", "niri.service"])
        }
        CompositorKind::Hyprland => {
            let dropin = format!("{home}/.config/hypr/gpu-shift.conf");
            let body = format!(
                "# Managed by gpu-shift\nenv = AQ_DRM_DEVICES,/dev/dri/by-path/pci-{render_gpu}-card\n"
            );
            write_user_file(&u, &dropin, &body)?;
            let _ = run_as_desktop_user(&u, "hyprctl", &["reload"]);
            Ok(())
        }
        CompositorKind::Sway => {
            let dropin = format!("{home}/.config/sway/gpu-shift.env");
            let body = format!("WLR_DRM_DEVICES=/dev/dri/by-path/pci-{render_gpu}-card\n");
            write_user_file(&u, &dropin, &body)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn restore_compositor_default(kind: CompositorKind, restart: bool) -> Result<(), String> {
    let u = resolve_desktop_user();
    let home = &u.home;
    match kind {
        CompositorKind::Niri => {
            let dropin = format!("{home}/.config/niri/gpu-shift.kdl");
            if Path::new(&dropin).exists() {
                write_user_file(&u, &dropin, "// Managed by gpu-shift (default)\n")?;
            }
            if restart {
                run_as_desktop_user(&u, "niri", &["validate"])?;
                run_as_desktop_user(&u, "systemctl", &["--user", "restart", "niri.service"])?;
            }
            Ok(())
        }
        CompositorKind::Hyprland => {
            let dropin = format!("{home}/.config/hypr/gpu-shift.conf");
            if Path::new(&dropin).exists() {
                write_user_file(&u, &dropin, "# Managed by gpu-shift (default)\n")?;
            }
            if restart {
                let _ = run_as_desktop_user(&u, "hyprctl", &["reload"]);
            }
            Ok(())
        }
        CompositorKind::Sway => {
            let dropin = format!("{home}/.config/sway/gpu-shift.env");
            if Path::new(&dropin).exists() {
                let _ = fs::remove_file(&dropin);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn run_cmd(bin: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("无法执行 {bin}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(format!(
            "{bin} {} 退出码 {:?}: {}",
            args.join(" "),
            out.status.code(),
            if !stderr.is_empty() { stderr } else { stdout }
        ))
    }
}

fn append_log_file(path: &str, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::CompositorInfo;
    use crate::pci::{CompanionDevice, GpuRole};
    use crate::vm::VmOverview;

    fn mock_snapshot() -> SystemSnapshot {
        SystemSnapshot {
            gpus: vec![
                GpuDevice {
                    address: "0000:01:00.0".into(),
                    vendor: GpuVendor::Nvidia,
                    vendor_id: "0x10de".into(),
                    device_id: "0x2c02".into(),
                    class_hex: "0x030000".into(),
                    name: "GeForce RTX 5080".into(),
                    role: GpuRole::Discrete,
                    boot_vga: false,
                    driver: Some("nvidia".into()),
                    iommu_group: Some(12),
                    iommu_group_clean: true,
                    companions: vec![CompanionDevice {
                        address: "0000:01:00.1".into(),
                        vendor_id: "0x10de".into(),
                        device_id: "0x22e9".into(),
                        class_hex: "0x040300".into(),
                        driver: Some("snd_hda_intel".into()),
                        name: "NVIDIA Audio".into(),
                        is_same_slot: true,
                    }],
                    group_other_devices: Vec::new(),
                    drm_card: Some("/dev/dri/card1".into()),
                    drm_render: Some("/dev/dri/renderD128".into()),
                    users: Vec::new(),
                },
                GpuDevice {
                    address: "0000:10:00.0".into(),
                    vendor: GpuVendor::Amd,
                    vendor_id: "0x1002".into(),
                    device_id: "0x13c0".into(),
                    class_hex: "0x030000".into(),
                    name: "Radeon 610M".into(),
                    role: GpuRole::Integrated,
                    boot_vga: true,
                    driver: Some("amdgpu".into()),
                    iommu_group: Some(26),
                    iommu_group_clean: true,
                    companions: Vec::new(),
                    group_other_devices: Vec::new(),
                    drm_card: Some("/dev/dri/card0".into()),
                    drm_render: Some("/dev/dri/renderD129".into()),
                    users: Vec::new(),
                },
            ],
            compositor: CompositorInfo {
                kind: CompositorKind::Niri,
                pid: Some(1000),
                live_render_node: Some("/dev/dri/renderD128".into()),
                native_adapter_supported: true,
            },
            vms: VmOverview {
                virsh_available: true,
                virsh_error: None,
                vms: Vec::new(),
                kvmfr_exists: true,
                looking_glass_running: false,
            },
        }
    }

    #[test]
    fn test_detach_nvidia_plan_with_hostdev() {
        let snap = mock_snapshot();
        let cfg = AppConfig::from_snapshot(&snap);
        let plan = build_plan(
            &snap,
            &cfg,
            &ShiftAction::DetachGpu {
                pci_addr: "0000:01:00.0".into(),
                start_vm: Some("Win11".into()),
                launch_lg: true,
            },
        )
        .unwrap();
        assert!(plan.should_detach_systemd);
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, PlanStep::AttachHostdev { .. })));
        let out = execute_plan(&plan, true, DEFAULT_LOG_FILE);
        assert!(out.ok && out.dry_run);
    }

    #[test]
    fn test_hostdev_xml() {
        let xml = build_hostdev_xml("0000:01:00.0").unwrap();
        assert!(xml.contains("domain='0x0000' bus='0x01' slot='0x00' function='0x0'"));
    }

    #[test]
    fn test_xml_has_pci_hostdev_ignores_guest_addresses() {
        let sample = r#"
<domain type='kvm'>
  <devices>
    <interface type='network'>
      <model type='e1000e'/>
      <address type='pci' domain='0x0000' bus='0x01' slot='0x00' function='0x0'/>
    </interface>
    <hostdev mode='subsystem' type='pci' managed='yes'>
      <source>
        <address domain='0x0000' bus='0x01' slot='0x00' function='0x1'/>
      </source>
      <address type='pci' domain='0x0000' bus='0x05' slot='0x00' function='0x0'/>
    </hostdev>
  </devices>
</domain>
"#;
        assert!(!xml_has_pci_hostdev(sample, "0000:01:00.0"));
        assert!(xml_has_pci_hostdev(sample, "0000:01:00.1"));
        assert!(!xml_has_pci_hostdev(sample, "0000:05:00.0"));
    }

    #[test]
    fn test_boot_reset_skips_when_vfio_active() {
        let mut snap = mock_snapshot();
        snap.gpus[0].driver = Some("vfio-pci".into());
        let cfg = AppConfig::from_snapshot(&snap);
        let plan = build_plan(&snap, &cfg, &ShiftAction::BootReset).unwrap();
        assert!(matches!(plan.steps.first(), Some(PlanStep::Noop { .. })));
    }

    #[test]
    fn test_stop_vm_only_plan() {
        let snap = mock_snapshot();
        let cfg = AppConfig::from_snapshot(&snap);
        let plan = build_plan(
            &snap,
            &cfg,
            &ShiftAction::StopVm {
                vm_name: "Win11".into(),
                force: false,
            },
        )
        .unwrap();
        assert!(!plan.requires_root);
        assert!(!plan.should_detach_systemd);
        assert_eq!(plan.steps.len(), 1);
        assert!(matches!(
            plan.steps[0],
            PlanStep::StopVm { force: false, .. }
        ));
    }
}
