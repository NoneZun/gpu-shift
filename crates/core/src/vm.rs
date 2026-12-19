use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmInfo {
    pub name: String,
    pub state: String,
    pub state_zh: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmOverview {
    pub virsh_available: bool,
    pub virsh_error: Option<String>,
    pub vms: Vec<VmInfo>,
    pub kvmfr_exists: bool,
    pub looking_glass_running: bool,
}

pub fn discover_vms() -> VmOverview {
    let kvmfr_exists = Path::new("/dev/kvmfr0").exists();
    let looking_glass_running = check_looking_glass_running();

    let output = Command::new("virsh")
        .env("LC_ALL", "C")
        .args(["-c", "qemu:///system", "list", "--all"])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let vms = parse_virsh_list(&stdout);
            VmOverview {
                virsh_available: true,
                virsh_error: None,
                vms,
                kvmfr_exists,
                looking_glass_running,
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            VmOverview {
                virsh_available: false,
                virsh_error: Some(if err.is_empty() {
                    format!("virsh 退出码 {:?}", out.status.code())
                } else {
                    err
                }),
                vms: Vec::new(),
                kvmfr_exists,
                looking_glass_running,
            }
        }
        Err(e) => VmOverview {
            virsh_available: false,
            virsh_error: Some(format!("无法调用 virsh: {e}")),
            vms: Vec::new(),
            kvmfr_exists,
            looking_glass_running,
        },
    }
}

fn check_looking_glass_running() -> bool {
    if let Ok(out) = Command::new("systemctl")
        .args(["--user", "is-active", "looking-glass"])
        .output()
    {
        if out.status.success() {
            return true;
        }
    }
    Command::new("pgrep")
        .args(["-x", "looking-glass-client"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn parse_virsh_list(stdout: &str) -> Vec<VmInfo> {
    let mut vms = Vec::new();
    for line in stdout.lines().skip(2) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(_id) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let state = parts.collect::<Vec<_>>().join(" ");
        if state.is_empty() {
            continue;
        }
        let state_zh = translate_vm_state(&state).to_string();
        vms.push(VmInfo {
            name: name.to_string(),
            state,
            state_zh,
        });
    }
    vms
}

fn translate_vm_state(state: &str) -> &'static str {
    match state {
        "running" => "运行中",
        "shut off" => "已关闭",
        "paused" => "已暂停",
        "in shutdown" => "关机中",
        "crashed" => "崩溃",
        _ => "未知",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_virsh_list() {
        let sample = "\
 Id   Name    State
------------------------
 -    win11   shut off
 2    arch    running
";
        let vms = parse_virsh_list(sample);
        assert_eq!(vms.len(), 2);
        assert_eq!(vms[0].name, "win11");
        assert_eq!(vms[0].state_zh, "已关闭");
        assert_eq!(vms[1].name, "arch");
        assert_eq!(vms[1].state_zh, "运行中");
    }
}
