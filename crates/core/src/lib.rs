pub mod compositor;
pub mod config;
pub mod doctor;
pub mod engine;
pub mod pci;
pub mod proc_scan;
pub mod theme;
pub mod vm;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct SystemSnapshot {
    pub gpus: Vec<pci::GpuDevice>,
    pub compositor: compositor::CompositorInfo,
    pub vms: vm::VmOverview,
}

impl SystemSnapshot {
    pub fn collect() -> Self {
        let mut gpus = pci::discover_gpus();
        proc_scan::populate_gpu_users(&mut gpus);
        let compositor = compositor::detect_compositor();
        let vms = vm::discover_vms();
        Self {
            gpus,
            compositor,
            vms,
        }
    }
}
