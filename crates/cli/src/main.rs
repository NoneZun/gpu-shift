mod mcp;
mod tui;

use clap::{Parser, Subcommand};
use gpu_shift_core::config::AppConfig;
use gpu_shift_core::doctor::{run_doctor, CheckStatus};
use gpu_shift_core::engine::{build_plan, execute_plan, spawn_detached_worker, ShiftAction};
use gpu_shift_core::SystemSnapshot;
use serde_json::json;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "gpu-shift",
    version,
    about = "开箱即用的 Linux GPU 热切换与 VFIO 直通工具（纯 Rust 单二进制）"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动交互式终端控制台（默认）
    Tui,
    /// 启动 stdio MCP 服务，供 AI Agent 直接作为标准工具调用
    Mcp,
    /// 查看当前自动探测到的显卡、驱动、占卡进程、虚拟机与合成器状态
    Status {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
    /// 检查本机 IOMMU、vfio-pci、libvirt、KVMFR 与合成器就绪情况
    Doctor {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
    /// 查看当前生效配置（来自 ~/.config/gpu-shift/config.toml 或自动探测默认值）
    Config {
        /// 以 JSON 格式输出
        #[arg(long)]
        json: bool,
    },
    /// 根据本机自动探测结果生成默认配置文件（~/.config/gpu-shift/config.toml）
    InitConfig {
        /// 仅打印生成的配置内容，不写入磁盘
        #[arg(long)]
        print: bool,
        /// 覆盖已存在的配置文件
        #[arg(long)]
        force: bool,
    },
    /// 将指定 PCI 显卡移交至 vfio-pci（可选启动虚拟机与 Looking Glass）
    Detach {
        /// 目标显卡 PCI 地址（如 0000:01:00.0 或 01:00.0）
        pci_addr: String,
        /// 移交完成后启动的虚拟机名称
        #[arg(long)]
        vm: Option<String>,
        /// 启动虚拟机后同时拉起 Looking Glass
        #[arg(long)]
        lg: bool,
        /// 安全演练模式：仅展示执行步骤，不修改系统
        #[arg(long)]
        dry_run: bool,
        /// 以 JSON 格式输出计划与执行结果
        #[arg(long)]
        json: bool,
        /// 内部标志：已在 systemd-run 后台单元内执行，不再二次脱离
        #[arg(long, hide = true)]
        worker: bool,
    },
    /// 将指定 PCI 显卡从 vfio-pci 恢复至宿主机驱动
    Attach {
        /// 目标显卡 PCI 地址（如 0000:01:00.0 或 01:00.0）
        pci_addr: String,
        /// 恢复前先关闭的虚拟机名称
        #[arg(long)]
        vm: Option<String>,
        /// 强制断电销毁虚拟机
        #[arg(long)]
        force: bool,
        /// 安全演练模式：仅展示执行步骤，不修改系统
        #[arg(long)]
        dry_run: bool,
        /// 以 JSON 格式输出计划与执行结果
        #[arg(long)]
        json: bool,
        /// 内部标志：已在 systemd-run 后台单元内执行，不再二次脱离
        #[arg(long, hide = true)]
        worker: bool,
    },
    /// 启动或仅关闭指定虚拟机（可选拉起 Looking Glass）
    Vm {
        name: String,
        /// 仅关闭虚拟机（优雅关机，不还原显卡）
        #[arg(long)]
        stop: bool,
        /// 配合 --stop 使用：强制断电销毁虚拟机
        #[arg(long)]
        force: bool,
        #[arg(long)]
        lg: bool,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        worker: bool,
    },
    /// 拉起 Looking Glass 客户端
    Lg {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        worker: bool,
    },
    /// 恢复桌面合成器默认多显配置（供开机自启服务调用）
    BootReset {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        worker: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        None | Some(Commands::Tui) => match tui::run_tui() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("TUI 启动失败: {e}");
                ExitCode::FAILURE
            }
        },
        Some(Commands::Mcp) => match mcp::run_mcp_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("MCP 服务异常退出: {e}");
                ExitCode::FAILURE
            }
        },
        Some(Commands::Status { json }) => cmd_status(json),
        Some(Commands::Doctor { json }) => cmd_doctor(json),
        Some(Commands::Config { json }) => cmd_show_config(json),
        Some(Commands::InitConfig { print, force }) => cmd_init_config(print, force),
        Some(Commands::Detach {
            pci_addr,
            vm,
            lg,
            dry_run,
            json,
            worker,
        }) => {
            let mut raw_args = vec!["detach".into(), pci_addr.clone()];
            if let Some(v) = &vm {
                raw_args.push("--vm".into());
                raw_args.push(v.clone());
            }
            if lg {
                raw_args.push("--lg".into());
            }
            run_action(
                ShiftAction::DetachGpu {
                    pci_addr,
                    start_vm: vm,
                    launch_lg: lg,
                },
                dry_run,
                json,
                worker,
                &raw_args,
            )
        }
        Some(Commands::Attach {
            pci_addr,
            vm,
            force,
            dry_run,
            json,
            worker,
        }) => {
            let mut raw_args = vec!["attach".into(), pci_addr.clone()];
            if let Some(v) = &vm {
                raw_args.push("--vm".into());
                raw_args.push(v.clone());
            }
            if force {
                raw_args.push("--force".into());
            }
            run_action(
                ShiftAction::AttachGpu {
                    pci_addr,
                    stop_vm: vm,
                    force_vm_destroy: force,
                },
                dry_run,
                json,
                worker,
                &raw_args,
            )
        }
        Some(Commands::Vm {
            name,
            stop,
            force,
            lg,
            dry_run,
            json,
            worker,
        }) => {
            let action = if stop {
                ShiftAction::StopVm {
                    vm_name: name,
                    force,
                }
            } else {
                ShiftAction::StartVm {
                    vm_name: name,
                    launch_lg: lg,
                }
            };
            run_action(action, dry_run, json, worker, &[])
        }
        Some(Commands::Lg {
            dry_run,
            json,
            worker,
        }) => run_action(ShiftAction::LaunchLookingGlass, dry_run, json, worker, &[]),
        Some(Commands::BootReset {
            dry_run,
            json,
            worker,
        }) => run_action(ShiftAction::BootReset, dry_run, json, worker, &[]),
    }
}

fn run_action(
    action: ShiftAction,
    dry_run: bool,
    as_json: bool,
    is_worker: bool,
    cli_args: &[String],
) -> ExitCode {
    let snap = SystemSnapshot::collect();
    let (cfg, _) = AppConfig::load_or_default(&snap);
    let plan = match build_plan(&snap, &cfg, &action) {
        Ok(p) => p,
        Err(e) => {
            if as_json {
                println!("{}", json!({ "ok": false, "error": e }));
            } else {
                eprintln!("无法生成执行计划: {e}");
            }
            return ExitCode::FAILURE;
        }
    };

    if !dry_run && !is_worker && plan.should_detach_systemd && !cli_args.is_empty() {
        return match spawn_detached_worker(cli_args) {
            Ok(unit) => {
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "dry_run": false,
                            "detached": true,
                            "unit": unit,
                            "log_file": cfg.log_file,
                            "plan": plan
                        }))
                        .unwrap_or_default()
                    );
                } else {
                    println!(
                        "已提交脱离后台任务 ({unit})，重启合成器不会中断；日志位于 {}",
                        cfg.log_file
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                if as_json {
                    println!("{}", json!({ "ok": false, "error": e }));
                } else {
                    eprintln!("{e}");
                }
                ExitCode::FAILURE
            }
        };
    }

    let outcome = execute_plan(&plan, dry_run, &cfg.log_file);
    if as_json {
        match serde_json::to_string_pretty(&json!({
            "plan": plan,
            "outcome": outcome
        })) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("JSON 序列化失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        for line in &outcome.logs {
            println!("{line}");
        }
    }

    if outcome.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_show_config(as_json: bool) -> ExitCode {
    let snap = SystemSnapshot::collect();
    let (cfg, from_file) = AppConfig::load_or_default(&snap);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "from_file": from_file,
                "path": AppConfig::default_path(),
                "config": cfg
            }))
            .unwrap_or_default()
        );
        return ExitCode::SUCCESS;
    }

    println!(
        "# 来源: {}\n",
        if from_file {
            AppConfig::default_path().display().to_string()
        } else {
            "自动探测默认值（尚未保存到磁盘）".into()
        }
    );
    match cfg.to_toml_pretty() {
        Ok(s) => {
            println!("{s}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("配置序列化失败: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_status(as_json: bool) -> ExitCode {
    let snap = SystemSnapshot::collect();
    if as_json {
        match serde_json::to_string_pretty(&snap) {
            Ok(s) => {
                println!("{s}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("JSON 序列化失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    println!("◆ gpu-shift — 硬件与系统状态（自动探测）\n");

    if snap.gpus.is_empty() {
        println!("未检测到任何 GPU 设备。");
    } else {
        for (i, gpu) in snap.gpus.iter().enumerate() {
            let group_txt = match gpu.iommu_group {
                Some(g) if gpu.iommu_group_clean => format!("Group {g} (干净)"),
                Some(g) => format!("Group {g} (含 {} 个其他设备)", gpu.group_other_devices.len()),
                None => "无 IOMMU".to_string(),
            };
            let dri_txt = match (&gpu.drm_card, &gpu.drm_render) {
                (Some(c), Some(r)) => format!("{c}, {r}"),
                (Some(c), None) => c.clone(),
                (None, Some(r)) => r.clone(),
                (None, None) => "无 DRM 节点".to_string(),
            };
            let users_txt = if gpu.users.is_empty() {
                "无（当前用户视角）".to_string()
            } else {
                let preview: Vec<String> = gpu
                    .users
                    .iter()
                    .take(4)
                    .map(|u| format!("{}({})", u.comm, u.pid))
                    .collect();
                let suffix = if gpu.users.len() > 4 { "…" } else { "" };
                format!("{} 个: {}{suffix}", gpu.users.len(), preview.join(", "))
            };

            println!(
                "[{}] [{}] {} ({})",
                i + 1,
                gpu.role.zh_label(),
                gpu.name,
                gpu.address
            );
            println!(
                "    驱动: {:<12}  IOMMU: {:<18}  DRM: {}",
                gpu.driver_display(),
                group_txt,
                dri_txt
            );
            if !gpu.companions.is_empty() {
                let comp_list: Vec<String> = gpu
                    .companions
                    .iter()
                    .map(|c| {
                        format!(
                            "{} [{}]",
                            c.address,
                            c.driver.as_deref().unwrap_or("未绑定")
                        )
                    })
                    .collect();
                println!("    同槽附属: {}", comp_list.join(", "));
            }
            println!("    占卡进程: {users_txt}");
        }
    }

    println!();
    println!(
        "桌面合成器: {} {}",
        snap.compositor.kind.label(),
        snap.compositor
            .live_render_node
            .as_deref()
            .map(|n| format!("(渲染节点 {n})"))
            .unwrap_or_default()
    );

    if snap.vms.virsh_available {
        if snap.vms.vms.is_empty() {
            println!("虚拟机: 无已定义虚拟机");
        } else {
            let list: Vec<String> = snap
                .vms
                .vms
                .iter()
                .map(|v| format!("{} ({})", v.name, v.state_zh))
                .collect();
            println!("虚拟机: {}", list.join(" · "));
        }
    } else {
        println!(
            "虚拟机: virsh 不可用 ({})",
            snap.vms.virsh_error.as_deref().unwrap_or("未知错误")
        );
    }

    println!(
        "Looking Glass: {}  |  KVMFR (/dev/kvmfr0): {}",
        if snap.vms.looking_glass_running {
            "运行中"
        } else {
            "未运行"
        },
        if snap.vms.kvmfr_exists { "就绪" } else { "未检测到" }
    );

    ExitCode::SUCCESS
}

fn cmd_doctor(as_json: bool) -> ExitCode {
    let snap = SystemSnapshot::collect();
    let report = run_doctor(&snap);

    if as_json {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => {
                println!("{s}");
                return if report.fail_count == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }
            Err(e) => {
                eprintln!("JSON 序列化失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    println!("◆ gpu-shift doctor — 环境体检\n");
    for item in &report.checks {
        let icon = match item.status {
            CheckStatus::Pass => "[OK]  ",
            CheckStatus::Warn => "[WARN]",
            CheckStatus::Fail => "[FAIL]",
        };
        println!("{icon} {}: {}", item.title, item.detail);
        if let Some(hint) = &item.hint {
            println!("       -> {hint}");
        }
    }

    println!(
        "\n汇总: {} 通过 · {} 警告 · {} 失败",
        report.pass_count, report.warn_count, report.fail_count
    );

    if report.fail_count == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_init_config(print_only: bool, force: bool) -> ExitCode {
    let snap = SystemSnapshot::collect();
    let cfg = AppConfig::from_snapshot(&snap);
    let toml_text = match cfg.to_toml_pretty() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("配置生成失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    if print_only {
        println!("{toml_text}");
        return ExitCode::SUCCESS;
    }

    let path = AppConfig::default_path();
    if path.exists() && !force {
        eprintln!("配置文件已存在: {}（如需覆盖请加 --force）", path.display());
        return ExitCode::FAILURE;
    }

    if let Err(e) = cfg.save_to(&path) {
        eprintln!("写入配置失败 ({}): {e}", path.display());
        return ExitCode::FAILURE;
    }
    println!("已生成配置文件: {}", path.display());
    ExitCode::SUCCESS
}
