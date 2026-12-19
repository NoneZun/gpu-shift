use crate::compositor::CompositorKind;
use crate::pci::GpuRole;
use crate::SystemSnapshot;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

fn default_true() -> bool {
    true
}

fn default_log_file() -> String {
    "/var/log/gpu-shift.log".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub default_vm: Option<String>,
    pub compositor: CompositorKind,
    pub host_gpu: Option<String>,
    pub guest_gpu: Option<String>,
    #[serde(default = "default_true")]
    pub looking_glass_enabled: bool,
    #[serde(default = "default_true")]
    pub auto_manage_hostdev: bool,
    #[serde(default = "default_true")]
    pub detach_via_systemd: bool,
    #[serde(default = "default_log_file")]
    pub log_file: String,
}

impl AppConfig {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("/tmp"));
                home.join(".config")
            });
        base.join("gpu-shift").join("config.toml")
    }

    pub fn from_snapshot(snap: &SystemSnapshot) -> Self {
        let guest_gpu = snap
            .gpus
            .iter()
            .find(|g| g.role == GpuRole::Discrete)
            .or_else(|| snap.gpus.first())
            .map(|g| g.address.clone());

        let host_gpu = snap
            .gpus
            .iter()
            .find(|g| g.role == GpuRole::Integrated)
            .or_else(|| {
                snap.gpus
                    .iter()
                    .find(|g| Some(&g.address) != guest_gpu.as_ref())
            })
            .map(|g| g.address.clone());

        let default_vm = snap.vms.vms.first().map(|v| v.name.clone());

        Self {
            default_vm,
            compositor: snap.compositor.kind,
            host_gpu,
            guest_gpu,
            looking_glass_enabled: snap.vms.kvmfr_exists,
            auto_manage_hostdev: true,
            detach_via_systemd: true,
            log_file: default_log_file(),
        }
    }

    /// 优先加载 ~/.config/gpu-shift/config.toml；不存在或损坏时按实时探测结果生成内存默认配置。
    pub fn load_or_default(snap: &SystemSnapshot) -> (Self, bool) {
        let path = Self::default_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<AppConfig>(&text) {
                return (cfg, true);
            }
        }
        (Self::from_snapshot(snap), false)
    }

    pub fn to_toml_pretty(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    pub fn save_default(&self) -> std::io::Result<PathBuf> {
        let path = Self::default_path();
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = self
            .to_toml_pretty()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(path, body)
    }
}
