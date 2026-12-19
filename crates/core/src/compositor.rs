use serde::{Deserialize, Serialize};
use std::fs;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompositorKind {
    Niri,
    Hyprland,
    Sway,
    Kwin,
    Gnome,
    Generic,
}

impl CompositorKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Niri => "niri",
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway",
            Self::Kwin => "KDE KWin",
            Self::Gnome => "GNOME Mutter",
            Self::Generic => "通用 / 无合成器",
        }
    }

    pub fn has_native_adapter(&self) -> bool {
        matches!(self, Self::Niri | Self::Hyprland | Self::Sway)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompositorInfo {
    pub kind: CompositorKind,
    pub pid: Option<u32>,
    pub live_render_node: Option<String>,
    pub native_adapter_supported: bool,
}

pub fn detect_compositor() -> CompositorInfo {
    let candidates: &[(&str, CompositorKind)] = &[
        ("niri", CompositorKind::Niri),
        ("Hyprland", CompositorKind::Hyprland),
        ("sway", CompositorKind::Sway),
        ("kwin_wayland", CompositorKind::Kwin),
        ("gnome-shell", CompositorKind::Gnome),
    ];

    for &(proc_name, kind) in candidates {
        if let Some(pid) = find_process_pid(proc_name) {
            let live_render_node = find_process_render_node(pid);
            return CompositorInfo {
                kind,
                pid: Some(pid),
                live_render_node,
                native_adapter_supported: kind.has_native_adapter(),
            };
        }
    }

    CompositorInfo {
        kind: CompositorKind::Generic,
        pid: None,
        live_render_node: None,
        native_adapter_supported: false,
    }
}

fn find_process_pid(exact_name: &str) -> Option<u32> {
    let out = Command::new("pgrep").args(["-x", exact_name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .and_then(|line| line.trim().parse::<u32>().ok())
}

fn find_process_render_node(pid: u32) -> Option<String> {
    let fd_dir = format!("/proc/{pid}/fd");
    let entries = fs::read_dir(fd_dir).ok()?;
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let s = target.to_string_lossy();
        if s.starts_with("/dev/dri/renderD") {
            return Some(s.into_owned());
        }
    }
    None
}
