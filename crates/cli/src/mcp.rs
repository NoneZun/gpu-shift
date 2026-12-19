use gpu_shift_core::config::AppConfig;
use gpu_shift_core::doctor::run_doctor;
use gpu_shift_core::engine::{build_plan, execute_plan, spawn_detached_worker, ShiftAction};
use gpu_shift_core::SystemSnapshot;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn run_mcp_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = handle_jsonrpc_request(&req) {
            writeln!(stdout, "{resp}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn handle_jsonrpc_request(req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();

    // 通知类消息没有 id，不返回响应
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "gpu-shift",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let (text, is_error) = dispatch_tool(name, &args);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": is_error
                }
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "gpu_shift_status",
            "description": "Auto-discover all GPUs, PCI addresses, IOMMU groups, current drivers, holding processes, libvirt VMs, Looking Glass/KVMFR, and active desktop compositor.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "gpu_shift_doctor",
            "description": "Run system diagnostics checking IOMMU, GPU isolation, vfio-pci, libvirt, KVMFR, and compositor adapter readiness.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "gpu_shift_config",
            "description": "Read active gpu-shift configuration (default VM, guest/host GPUs, compositor adapter, hostdev and systemd-run switches).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "gpu_shift_detach",
            "description": "Plan or execute detaching a GPU to vfio-pci (optionally starting a VM and Looking Glass). Defaults to dry_run=true for safety.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pci_addr": { "type": "string", "description": "PCI address of target GPU, e.g. 0000:01:00.0" },
                    "vm": { "type": "string", "description": "Optional VM name to start after binding vfio-pci" },
                    "lg": { "type": "boolean", "description": "Whether to launch Looking Glass after starting VM" },
                    "dry_run": { "type": "boolean", "description": "Preview execution plan without modifying system (default: true)" }
                },
                "required": ["pci_addr"]
            }
        },
        {
            "name": "gpu_shift_attach",
            "description": "Plan or execute restoring a VFIO GPU back to the host driver. Defaults to dry_run=true for safety.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pci_addr": { "type": "string", "description": "PCI address of target GPU, e.g. 0000:01:00.0" },
                    "vm": { "type": "string", "description": "Optional VM name to shut down before restoring" },
                    "force": { "type": "boolean", "description": "Force-destroy VM instead of graceful shutdown" },
                    "dry_run": { "type": "boolean", "description": "Preview execution plan without modifying system (default: true)" }
                },
                "required": ["pci_addr"]
            }
        }
    ])
}

fn dispatch_tool(name: &str, args: &Value) -> (String, bool) {
    match name {
        "gpu_shift_status" => {
            let snap = SystemSnapshot::collect();
            serialize_result(&snap)
        }
        "gpu_shift_doctor" => {
            let snap = SystemSnapshot::collect();
            let rep = run_doctor(&snap);
            serialize_result(&rep)
        }
        "gpu_shift_config" => {
            let snap = SystemSnapshot::collect();
            let (cfg, from_file) = AppConfig::load_or_default(&snap);
            serialize_result(&json!({
                "from_file": from_file,
                "path": AppConfig::default_path(),
                "config": cfg
            }))
        }
        "gpu_shift_detach" => {
            let Some(pci_addr) = args.get("pci_addr").and_then(Value::as_str) else {
                return ("缺少必填参数 pci_addr".into(), true);
            };
            let vm = args.get("vm").and_then(Value::as_str).map(str::to_string);
            let lg = args.get("lg").and_then(Value::as_bool).unwrap_or(false);
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

            let mut cli_args = vec!["detach".into(), pci_addr.to_string()];
            if let Some(v) = &vm {
                cli_args.push("--vm".into());
                cli_args.push(v.clone());
            }
            if lg {
                cli_args.push("--lg".into());
            }

            run_mcp_action(
                ShiftAction::DetachGpu {
                    pci_addr: pci_addr.to_string(),
                    start_vm: vm,
                    launch_lg: lg,
                },
                dry_run,
                &cli_args,
            )
        }
        "gpu_shift_attach" => {
            let Some(pci_addr) = args.get("pci_addr").and_then(Value::as_str) else {
                return ("缺少必填参数 pci_addr".into(), true);
            };
            let vm = args.get("vm").and_then(Value::as_str).map(str::to_string);
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(true);

            let mut cli_args = vec!["attach".into(), pci_addr.to_string()];
            if let Some(v) = &vm {
                cli_args.push("--vm".into());
                cli_args.push(v.clone());
            }
            if force {
                cli_args.push("--force".into());
            }

            run_mcp_action(
                ShiftAction::AttachGpu {
                    pci_addr: pci_addr.to_string(),
                    stop_vm: vm,
                    force_vm_destroy: force,
                },
                dry_run,
                &cli_args,
            )
        }
        _ => (format!("未知工具: {name}"), true),
    }
}

fn run_mcp_action(action: ShiftAction, dry_run: bool, cli_args: &[String]) -> (String, bool) {
    let snap = SystemSnapshot::collect();
    let (cfg, _) = AppConfig::load_or_default(&snap);
    let plan = match build_plan(&snap, &cfg, &action) {
        Ok(p) => p,
        Err(e) => return (e, true),
    };

    if !dry_run && plan.should_detach_systemd && !cli_args.is_empty() {
        return match spawn_detached_worker(cli_args) {
            Ok(unit) => serialize_result(&json!({
                "ok": true,
                "dry_run": false,
                "detached": true,
                "unit": unit,
                "log_file": cfg.log_file,
                "plan": plan
            })),
            Err(e) => (e, true),
        };
    }

    let outcome = execute_plan(&plan, dry_run, &cfg.log_file);
    let ok = outcome.ok;
    let (txt, ser_err) = serialize_result(&json!({
        "plan": plan,
        "outcome": outcome
    }));
    (txt, ser_err || !ok)
}

fn serialize_result<T: serde::Serialize>(val: &T) -> (String, bool) {
    match serde_json::to_string_pretty(val) {
        Ok(s) => (s, false),
        Err(e) => (format!("JSON 序列化失败: {e}"), true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mcp_initialize_and_tools_list() {
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        let init_resp = handle_jsonrpc_request(&init_req).unwrap();
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "gpu-shift");

        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        });
        let list_resp = handle_jsonrpc_request(&list_req).unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
    }

    #[test]
    fn test_mcp_call_doctor() {
        let call_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "gpu_shift_doctor",
                "arguments": {}
            }
        });
        let resp = handle_jsonrpc_request(&call_req).unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"checks\""));
    }
}
