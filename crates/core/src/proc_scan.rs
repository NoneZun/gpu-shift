use crate::pci::{GpuDevice, GpuProcessUser, GpuVendor};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// 扫描 /proc/<pid>/fd，为每张 GPU 填充当前占用其 DRM / NVIDIA 设备节点的进程列表。
pub fn populate_gpu_users(gpus: &mut [GpuDevice]) {
    if gpus.is_empty() {
        return;
    }

    // 建立 node -> gpu_index 的映射
    let mut node_to_gpu: BTreeMap<String, usize> = BTreeMap::new();
    let mut nvidia_gpu_idx: Option<usize> = None;

    for (idx, gpu) in gpus.iter().enumerate() {
        if let Some(card) = &gpu.drm_card {
            node_to_gpu.insert(card.clone(), idx);
        }
        if let Some(render) = &gpu.drm_render {
            node_to_gpu.insert(render.clone(), idx);
        }
        if gpu.vendor == GpuVendor::Nvidia && nvidia_gpu_idx.is_none() {
            nvidia_gpu_idx = Some(idx);
        }
    }

    let mut per_gpu: Vec<BTreeMap<u32, (String, BTreeSet<String>)>> =
        vec![BTreeMap::new(); gpus.len()];

    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return;
    };

    for entry in proc_entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = fs::read_dir(fd_dir) else {
            continue;
        };

        let mut matched: Vec<(usize, String)> = Vec::new();
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let target_str = target.to_string_lossy();
            if let Some(&gpu_idx) = node_to_gpu.get(target_str.as_ref()) {
                matched.push((gpu_idx, target_str.into_owned()));
            } else if target_str.starts_with("/dev/nvidia")
                && !target_str.starts_with("/dev/nvidia-uvm")
            {
                if let Some(nv_idx) = nvidia_gpu_idx {
                    matched.push((nv_idx, target_str.into_owned()));
                }
            }
        }

        if matched.is_empty() {
            continue;
        }

        let comm = read_comm(entry.path()).unwrap_or_else(|| pid.to_string());
        for (gpu_idx, node) in matched {
            let rec = per_gpu[gpu_idx]
                .entry(pid)
                .or_insert_with(|| (comm.clone(), BTreeSet::new()));
            rec.1.insert(node);
        }
    }

    for (idx, gpu) in gpus.iter_mut().enumerate() {
        gpu.users = per_gpu[idx]
            .iter()
            .map(|(&pid, (comm, nodes))| GpuProcessUser {
                pid,
                comm: comm.clone(),
                nodes: nodes.iter().cloned().collect(),
            })
            .collect();
    }
}

fn read_comm(proc_dir: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(proc_dir.as_ref().join("comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
