use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use std::cell::Cell;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use gpu_shift_core::compositor::CompositorKind;
use gpu_shift_core::config::AppConfig;
use gpu_shift_core::doctor::{run_doctor, CheckStatus};
use gpu_shift_core::engine::{
    build_plan, execute_plan, execute_plan_with_progress, spawn_detached_worker, ExecutionOutcome,
    ExecutionPlan, ShiftAction,
};
use gpu_shift_core::pci::GpuRole;
use gpu_shift_core::theme::{DmsTheme, Rgb};
use gpu_shift_core::SystemSnapshot;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::{Frame, Terminal};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

#[derive(Debug, Clone)]
struct MenuEntry {
    key: &'static str,
    icon: &'static str,
    title: &'static str,
    desc: &'static str,
}

const MENU_ITEMS: &[MenuEntry] = &[
    MenuEntry {
        key: "flow_passthrough",
        icon: "◆",
        title: "1. 直通 / 踢出显卡",
        desc: "自动列出本机显卡，选择移交 VFIO 的设备并可选是否启动虚拟机",
    },
    MenuEntry {
        key: "flow_restore",
        icon: "↺",
        title: "2. 恢复宿主机显卡",
        desc: "将 VFIO 设备归还宿主机驱动，并恢复桌面合成器默认多显配置",
    },
    MenuEntry {
        key: "flow_vm",
        icon: "▣",
        title: "3. 虚拟机与 Looking Glass",
        desc: "自动列出 libvirt 虚拟机，单独启动、仅关闭 VM 或拉起 Looking Glass",
    },
    MenuEntry {
        key: "refresh",
        icon: "⟳",
        title: "4. 刷新状态 & 环境体检",
        desc: "重新扫描显卡、占卡进程、虚拟机，并输出 doctor 体检结果",
    },
    MenuEntry {
        key: "dry_run_preview",
        icon: "◈",
        title: "5. 演练直通方案 (Dry-Run)",
        desc: "零风险预览每一步内核解绑、hostdev 与合成器切换计划",
    },
    MenuEntry {
        key: "settings",
        icon: "⚙",
        title: "6. 设置（默认虚拟机 / 显卡 / 合成器）",
        desc: "多虚拟机选择、默认直通/宿主卡、hostdev 自动挂摘与后台脱离开关",
    },
];

#[derive(Debug, Clone)]
enum ModalChoiceAction {
    PickVmForDetach(String),
    ConfirmPlan(ShiftAction),
    DryRunAction(ShiftAction),
    Cancel,
}

#[derive(Debug, Clone)]
struct ChoiceOption {
    label: String,
    action: ModalChoiceAction,
}

#[derive(Debug, Clone)]
enum ActiveModal {
    Choice {
        title: String,
        subtitle: String,
        options: Vec<ChoiceOption>,
        selected: usize,
    },
    Confirm {
        action: ShiftAction,
        plan: ExecutionPlan,
        selected: usize, // 0 = 安全演练, 1 = 确认执行, 2 = 取消
    },
    Settings {
        selected: usize, // 0..=7
        dirty: bool,
    },
}

const SETTINGS_ROWS: usize = 8;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone)]
struct TaskProgress {
    title: String,
    current_step: usize,
    total_steps: usize,
    step_desc: String,
    status: TaskStatus,
    started_at: Instant,
    finished_secs: Option<u64>,
}

impl TaskProgress {
    fn start(title: impl Into<String>, total_steps: usize) -> Self {
        Self {
            title: title.into(),
            current_step: 0,
            total_steps: total_steps.max(1),
            step_desc: "准备执行...".into(),
            status: TaskStatus::Running,
            started_at: Instant::now(),
            finished_secs: None,
        }
    }

    fn elapsed_secs(&self) -> u64 {
        self.finished_secs
            .unwrap_or_else(|| self.started_at.elapsed().as_secs())
    }

    fn ratio(&self) -> f64 {
        match self.status {
            TaskStatus::Succeeded => 1.0,
            _ => {
                if self.total_steps == 0 {
                    0.0
                } else {
                    let done_like = if self.status == TaskStatus::Running && self.current_step > 0 {
                        (self.current_step as f64 - 0.35).max(0.08)
                    } else {
                        self.current_step as f64
                    };
                    (done_like / self.total_steps as f64).clamp(0.0, 0.99)
                }
            }
        }
    }
}

enum BgEvent {
    Step {
        current: usize,
        total: usize,
        desc: String,
    },
    Done(ExecutionOutcome),
}

fn parse_step_progress_line(line: &str) -> Option<(usize, usize, String)> {
    let rest = line.strip_prefix('[')?;
    let (nums, desc) = rest.split_once(']')?;
    let (cur_s, tot_s) = nums.split_once('/')?;
    let cur: usize = cur_s.trim().parse().ok()?;
    let tot: usize = tot_s.trim().parse().ok()?;
    if tot == 0 || cur == 0 || cur > tot {
        return None;
    }
    Some((cur, tot, desc.trim().to_string()))
}

pub struct TuiApp {
    pub theme: DmsTheme,
    pub snapshot: SystemSnapshot,
    pub config: AppConfig,
    pub menu_idx: usize,
    pub logs: Vec<String>,
    modal: Option<ActiveModal>,
    pub should_quit: bool,
    last_refresh: Instant,
    last_log_poll: Instant,
    log_offset: u64,
    bg_rx: Option<mpsc::Receiver<BgEvent>>,
    task_progress: Option<TaskProgress>,
    menu_inner: Cell<Rect>,
    modal_outer: Cell<Rect>,
    modal_list_area: Cell<Rect>,
}

impl TuiApp {
    pub fn new() -> Self {
        let theme = DmsTheme::load();
        let snapshot = SystemSnapshot::collect();
        let (config, from_file) = AppConfig::load_or_default(&snapshot);

        let mut logs = vec![
            format!(
                "== gpu-shift v{} 已启动（主题: {}）==",
                env!("CARGO_PKG_VERSION"),
                theme.source
            ),
            format!(
                "自动探测: {} 张显卡 · {} 台虚拟机 · 合成器 {} · 配置: {}",
                snapshot.gpus.len(),
                snapshot.vms.vms.len(),
                snapshot.compositor.kind.label(),
                if from_file {
                    "已加载 config.toml"
                } else {
                    "自动推导默认值（按 s 可修改保存）"
                }
            ),
        ];
        let doc = run_doctor(&snapshot);
        logs.push(format!(
            "环境体检: {} 通过 · {} 警告 · {} 失败（按 d 查看详情，按 s 打开设置）",
            doc.pass_count, doc.warn_count, doc.fail_count
        ));

        let log_offset = std::fs::metadata(&config.log_file).map(|m| m.len()).unwrap_or(0);
        Self {
            theme,
            snapshot,
            config,
            menu_idx: 0,
            logs,
            modal: None,
            should_quit: false,
            last_refresh: Instant::now(),
            last_log_poll: Instant::now(),
            log_offset,
            bg_rx: None,
            task_progress: None,
            menu_inner: Cell::new(Rect::default()),
            modal_outer: Cell::new(Rect::default()),
            modal_list_area: Cell::new(Rect::default()),
        }
    }


    pub fn poll_log_file(&mut self) {
        self.last_log_poll = Instant::now();
        let Ok(mut f) = File::open(&self.config.log_file) else {
            return;
        };
        let Ok(meta) = f.metadata() else {
            return;
        };
        let len = meta.len();
        if len < self.log_offset {
            self.log_offset = 0;
        }
        if len == self.log_offset {
            return;
        }
        if f.seek(SeekFrom::Start(self.log_offset)).is_err() {
            return;
        }
        let mut buf = String::new();
        if f.read_to_string(&mut buf).is_ok() {
            self.log_offset = len;
            for line in buf.lines() {
                let trimmed = line.trim_end();
                if !trimmed.is_empty() {
                    self.push_log(trimmed.to_string());
                    self.update_progress_from_log_line(trimmed);
                }
            }
        }
    }

    fn update_progress_from_log_line(&mut self, line: &str) {
        if let Some((cur, tot, desc)) = parse_step_progress_line(line) {
            let tp = self
                .task_progress
                .get_or_insert_with(|| TaskProgress::start("后台任务", tot));
            tp.current_step = cur;
            tp.total_steps = tot;
            tp.step_desc = desc;
            tp.status = TaskStatus::Running;
            tp.finished_secs = None;
        } else if line.contains("== 操作完成 (rc=0) ==") {
            if let Some(tp) = &mut self.task_progress {
                tp.current_step = tp.total_steps;
                tp.step_desc = "全部步骤执行完成".into();
                tp.status = TaskStatus::Succeeded;
                tp.finished_secs = Some(tp.started_at.elapsed().as_secs());
            }
            self.refresh();
        } else if line.contains("== 操作中止") {
            if let Some(tp) = &mut self.task_progress {
                tp.status = TaskStatus::Failed;
                tp.finished_secs = Some(tp.started_at.elapsed().as_secs());
            }
            self.refresh();
        } else if let Some(err) = line.strip_prefix("[ERROR]") {
            if let Some(tp) = &mut self.task_progress {
                tp.step_desc = err.trim().to_string();
                tp.status = TaskStatus::Failed;
                tp.finished_secs = Some(tp.started_at.elapsed().as_secs());
            }
        }
    }

    pub fn poll_bg_task(&mut self) {
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.bg_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for ev in events {
            match ev {
                BgEvent::Step {
                    current,
                    total,
                    desc,
                } => {
                    let tp = self
                        .task_progress
                        .get_or_insert_with(|| TaskProgress::start("后台任务", total));
                    tp.current_step = current;
                    tp.total_steps = total;
                    tp.step_desc = desc;
                    tp.status = TaskStatus::Running;
                }
                BgEvent::Done(out) => {
                    self.bg_rx = None;
                    for l in &out.logs {
                        self.push_log(l.clone());
                    }
                    if let Some(tp) = &mut self.task_progress {
                        tp.finished_secs = Some(tp.started_at.elapsed().as_secs());
                        if out.ok {
                            tp.current_step = tp.total_steps;
                            tp.step_desc = "全部步骤执行完成".into();
                            tp.status = TaskStatus::Succeeded;
                        } else {
                            tp.status = TaskStatus::Failed;
                            if let Some(err_line) = out.logs.iter().rev().find(|l| l.contains("[ERROR]")) {
                                tp.step_desc = err_line.trim_start_matches("[ERROR]").trim().to_string();
                            }
                        }
                    }
                    self.refresh();
                }
            }
        }
        if disconnected {
            self.bg_rx = None;
        }
    }

    pub fn refresh(&mut self) {
        self.snapshot = SystemSnapshot::collect();
        self.last_refresh = Instant::now();
    }

    fn push_log(&mut self, line: impl Into<String>) {
        self.logs.push(line.into());
        if self.logs.len() > 200 {
            let drain = self.logs.len() - 200;
            self.logs.drain(0..drain);
        }
    }

    pub fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        if mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        if self.modal.is_some() {
            self.handle_modal_key(code);
            return;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.menu_idx = (self.menu_idx + 1) % MENU_ITEMS.len();
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.menu_idx = if self.menu_idx == 0 {
                    MENU_ITEMS.len() - 1
                } else {
                    self.menu_idx - 1
                };
            }
            KeyCode::Char('r') => {
                self.refresh();
                self.push_log("[OK] 已刷新硬件与虚拟机状态");
            }
            KeyCode::Char('d') => {
                self.run_doctor_to_log();
            }
            KeyCode::Char('s') => {
                self.open_settings_modal();
            }
            KeyCode::Enter => {
                self.activate_selected_menu();
            }
            _ => {}
        }
    }


    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let col = mouse.column;
        let row = mouse.row;
        let inside = |r: Rect| {
            r.width > 0
                && r.height > 0
                && col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        };

        match mouse.kind {
            MouseEventKind::ScrollDown => {
                self.handle_key(KeyCode::Down, KeyModifiers::NONE);
            }
            MouseEventKind::ScrollUp => {
                self.handle_key(KeyCode::Up, KeyModifiers::NONE);
            }
            MouseEventKind::Moved => {
                if let Some(modal) = &mut self.modal {
                    let list_r = self.modal_list_area.get();
                    if inside(list_r) {
                        let idx = (row - list_r.y) as usize;
                        match modal {
                            ActiveModal::Choice { options, selected, .. } => {
                                if idx < options.len() {
                                    *selected = idx;
                                }
                            }
                            ActiveModal::Confirm { selected, .. } => {
                                if idx < 3 {
                                    *selected = idx;
                                }
                            }
                            ActiveModal::Settings { selected, .. } => {
                                if idx < SETTINGS_ROWS {
                                    *selected = idx;
                                }
                            }
                        }
                    }
                } else {
                    let menu_r = self.menu_inner.get();
                    if inside(menu_r) {
                        let idx = ((row - menu_r.y) / 2) as usize;
                        if idx < MENU_ITEMS.len() {
                            self.menu_idx = idx;
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.modal.is_some() {
                    let outer_r = self.modal_outer.get();
                    if !inside(outer_r) {
                        self.modal = None;
                        return;
                    }
                    let list_r = self.modal_list_area.get();
                    if inside(list_r) {
                        let idx = (row - list_r.y) as usize;
                        let valid = match &mut self.modal {
                            Some(ActiveModal::Choice { options, selected, .. }) => {
                                if idx < options.len() {
                                    *selected = idx;
                                    true
                                } else {
                                    false
                                }
                            }
                            Some(ActiveModal::Confirm { selected, .. }) => {
                                if idx < 3 {
                                    *selected = idx;
                                    true
                                } else {
                                    false
                                }
                            }
                            Some(ActiveModal::Settings { selected, .. }) => {
                                if idx < SETTINGS_ROWS {
                                    *selected = idx;
                                    true
                                } else {
                                    false
                                }
                            }
                            None => false,
                        };
                        if valid {
                            self.handle_key(KeyCode::Enter, KeyModifiers::NONE);
                        }
                    }
                } else {
                    let menu_r = self.menu_inner.get();
                    if inside(menu_r) {
                        let idx = ((row - menu_r.y) / 2) as usize;
                        if idx < MENU_ITEMS.len() {
                            self.menu_idx = idx;
                            self.activate_selected_menu();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_modal_key(&mut self, code: KeyCode) {
        let Some(mut modal) = self.modal.take() else {
            return;
        };

        match &mut modal {
            ActiveModal::Choice {
                options, selected, ..
            } => match code {
                KeyCode::Esc | KeyCode::Char('q') => return,
                KeyCode::Char('j') | KeyCode::Down => {
                    if !options.is_empty() {
                        *selected = (*selected + 1) % options.len();
                    }
                    self.modal = Some(modal);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if !options.is_empty() {
                        *selected = if *selected == 0 {
                            options.len() - 1
                        } else {
                            *selected - 1
                        };
                    }
                    self.modal = Some(modal);
                }
                KeyCode::Enter => {
                    if let Some(opt) = options.get(*selected).cloned() {
                        self.dispatch_choice(opt.action);
                    }
                }
                _ => self.modal = Some(modal),
            },
            ActiveModal::Confirm {
                action,
                plan,
                selected,
            } => match code {
                KeyCode::Esc | KeyCode::Char('q') => return,
                KeyCode::Char('j') | KeyCode::Down => {
                    *selected = (*selected + 1) % 3;
                    self.modal = Some(modal);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *selected = if *selected == 0 { 2 } else { *selected - 1 };
                    self.modal = Some(modal);
                }
                KeyCode::Enter => match *selected {
                    0 => {
                        let out = execute_plan(plan, true, &self.config.log_file);
                        for l in out.logs {
                            self.push_log(l);
                        }
                    }
                    1 => {
                        if plan.should_detach_systemd {
                            let args = action_to_cli_args(action);
                            match spawn_detached_worker(&args) {
                                Ok(unit) => {
                                    self.task_progress = Some(TaskProgress::start(
                                        plan.summary.clone(),
                                        plan.steps.len(),
                                    ));
                                    self.push_log(format!(
                                        "[OK] 已提交脱离后台任务 ({unit})，日志写入 {}",
                                        self.config.log_file
                                    ));
                                }
                                Err(e) => {
                                    self.push_log(format!("[ERROR] {e}"));
                                }
                            }
                        } else {
                            if self.bg_rx.is_some() {
                                self.push_log("[WARN] 已有后台任务正在执行，请等待完成后再操作");
                            } else {
                                let plan_clone = plan.clone();
                                let log_file = self.config.log_file.clone();
                                self.task_progress = Some(TaskProgress::start(
                                    plan_clone.summary.clone(),
                                    plan_clone.steps.len(),
                                ));
                                self.push_log(format!(
                                    "[INFO] 正在后台执行: {}（界面保持可交互）",
                                    plan_clone.summary
                                ));
                                let (tx, rx) = mpsc::channel();
                                self.bg_rx = Some(rx);
                                std::thread::spawn(move || {
                                    let tx_step = tx.clone();
                                    let out = execute_plan_with_progress(
                                        &plan_clone,
                                        false,
                                        &log_file,
                                        |current, total, desc| {
                                            let _ = tx_step.send(BgEvent::Step {
                                                current,
                                                total,
                                                desc: desc.to_string(),
                                            });
                                        },
                                    );
                                    let _ = tx.send(BgEvent::Done(out));
                                });
                            }
                        }
                    }
                    _ => {}
                },
                _ => self.modal = Some(modal),
            },
            ActiveModal::Settings { selected, dirty } => match code {
                KeyCode::Esc | KeyCode::Char('q') => return,
                KeyCode::Char('j') | KeyCode::Down => {
                    *selected = (*selected + 1) % SETTINGS_ROWS;
                    self.modal = Some(modal);
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *selected = if *selected == 0 {
                        SETTINGS_ROWS - 1
                    } else {
                        *selected - 1
                    };
                    self.modal = Some(modal);
                }
                KeyCode::Enter | KeyCode::Right | KeyCode::Char(' ') => {
                    let row = *selected;
                    if row == 7 {
                        match self.config.save_default() {
                            Ok(path) => {
                                self.push_log(format!("[OK] 设置已保存至 {}", path.display()));
                                return;
                            }
                            Err(e) => {
                                self.push_log(format!("[ERROR] 保存设置失败: {e}"));
                                self.modal = Some(modal);
                            }
                        }
                    } else {
                        self.cycle_setting(row, true);
                        *dirty = true;
                        self.modal = Some(modal);
                    }
                }
                KeyCode::Left => {
                    let row = *selected;
                    if row < 7 {
                        self.cycle_setting(row, false);
                        *dirty = true;
                    }
                    self.modal = Some(modal);
                }
                _ => self.modal = Some(modal),
            },
        }
    }

    fn cycle_setting(&mut self, row: usize, forward: bool) {
        match row {
            // 0: 默认虚拟机（含“无 / 每次询问”）
            0 => {
                let mut choices: Vec<Option<String>> = vec![None];
                for vm in &self.snapshot.vms.vms {
                    choices.push(Some(vm.name.clone()));
                }
                let cur = choices
                    .iter()
                    .position(|c| c == &self.config.default_vm)
                    .unwrap_or(0);
                let next = step_index(cur, choices.len(), forward);
                self.config.default_vm = choices[next].clone();
            }
            // 1: 默认直通显卡 (Guest GPU)
            1 => {
                let mut choices: Vec<Option<String>> = self
                    .snapshot
                    .gpus
                    .iter()
                    .map(|g| Some(g.address.clone()))
                    .collect();
                choices.push(None);
                let cur = choices
                    .iter()
                    .position(|c| c == &self.config.guest_gpu)
                    .unwrap_or(0);
                let next = step_index(cur, choices.len(), forward);
                self.config.guest_gpu = choices[next].clone();
            }
            // 2: 默认宿主机显卡 (Host GPU)
            2 => {
                let mut choices: Vec<Option<String>> = self
                    .snapshot
                    .gpus
                    .iter()
                    .map(|g| Some(g.address.clone()))
                    .collect();
                choices.push(None);
                let cur = choices
                    .iter()
                    .position(|c| c == &self.config.host_gpu)
                    .unwrap_or(0);
                let next = step_index(cur, choices.len(), forward);
                self.config.host_gpu = choices[next].clone();
            }
            // 3: 桌面合成器适配
            3 => {
                const KINDS: &[CompositorKind] = &[
                    CompositorKind::Niri,
                    CompositorKind::Hyprland,
                    CompositorKind::Sway,
                    CompositorKind::Generic,
                ];
                let cur = KINDS
                    .iter()
                    .position(|k| *k == self.config.compositor)
                    .unwrap_or(0);
                let next = step_index(cur, KINDS.len(), forward);
                self.config.compositor = KINDS[next];
            }
            // 4: Looking Glass 默认联动
            4 => self.config.looking_glass_enabled = !self.config.looking_glass_enabled,
            // 5: 自动管理 VM hostdev
            5 => self.config.auto_manage_hostdev = !self.config.auto_manage_hostdev,
            // 6: systemd-run 后台脱离
            6 => self.config.detach_via_systemd = !self.config.detach_via_systemd,
            _ => {}
        }
    }

    fn activate_selected_menu(&mut self) {
        let key = MENU_ITEMS[self.menu_idx].key;
        match key {
            "flow_passthrough" => self.open_passthrough_modal(),
            "flow_restore" => self.open_restore_modal(),
            "flow_vm" => self.open_vm_modal(),
            "refresh" => {
                self.refresh();
                self.run_doctor_to_log();
            }
            "dry_run_preview" => self.open_dry_run_modal(),
            "settings" => self.open_settings_modal(),
            _ => {}
        }
    }

    fn open_settings_modal(&mut self) {
        self.modal = Some(ActiveModal::Settings {
            selected: 0,
            dirty: false,
        });
    }

    fn open_passthrough_modal(&mut self) {
        let mut options = Vec::new();
        for gpu in &self.snapshot.gpus {
            let status_tag = if gpu.is_vfio() {
                "当前已在 VFIO"
            } else {
                gpu.driver_display()
            };
            let is_default = self.config.guest_gpu.as_deref() == Some(gpu.address.as_str());
            let mark = if is_default { " ★" } else { "" };
            let label = format!(
                "[{}] {} ({}) — {}{}",
                gpu.role.zh_label(),
                short_gpu_name(&gpu.name),
                gpu.address,
                status_tag,
                mark
            );
            let action = if gpu.role == GpuRole::Discrete && !self.snapshot.vms.vms.is_empty() {
                ModalChoiceAction::PickVmForDetach(gpu.address.clone())
            } else {
                ModalChoiceAction::ConfirmPlan(ShiftAction::DetachGpu {
                    pci_addr: gpu.address.clone(),
                    start_vm: None,
                    launch_lg: false,
                })
            };
            options.push(ChoiceOption { label, action });
        }
        options.push(ChoiceOption {
            label: "返回 / 取消".into(),
            action: ModalChoiceAction::Cancel,
        });

        self.modal = Some(ActiveModal::Choice {
            title: "选择要直通 / 踢出的显卡".into(),
            subtitle: "★ 为设置中的默认直通卡（列表由 sysfs 自动探测生成）：".into(),
            options,
            selected: 0,
        });
    }

    fn open_restore_modal(&mut self) {
        let default_vm = self
            .config
            .default_vm
            .clone()
            .or_else(|| self.snapshot.vms.vms.first().map(|v| v.name.clone()));
        let mut options = Vec::new();
        for gpu in &self.snapshot.gpus {
            let short = short_gpu_name(&gpu.name);
            let vm_hint = if gpu.role == GpuRole::Discrete {
                default_vm
                    .as_deref()
                    .map(|v| format!("（先关 {v}）"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            options.push(ChoiceOption {
                label: format!(
                    "恢复 [{}] {} ({}){}",
                    gpu.role.zh_label(),
                    short,
                    gpu.address,
                    vm_hint
                ),
                action: ModalChoiceAction::ConfirmPlan(ShiftAction::AttachGpu {
                    pci_addr: gpu.address.clone(),
                    stop_vm: if gpu.role == GpuRole::Discrete {
                        default_vm.clone()
                    } else {
                        None
                    },
                    force_vm_destroy: false,
                }),
            });
            if gpu.role == GpuRole::Discrete && default_vm.is_some() {
                options.push(ChoiceOption {
                    label: format!(
                        "强制断电关机并恢复 {} ({})",
                        short, gpu.address
                    ),
                    action: ModalChoiceAction::ConfirmPlan(ShiftAction::AttachGpu {
                        pci_addr: gpu.address.clone(),
                        stop_vm: default_vm.clone(),
                        force_vm_destroy: true,
                    }),
                });
            }
        }
        options.push(ChoiceOption {
            label: "返回 / 取消".into(),
            action: ModalChoiceAction::Cancel,
        });

        self.modal = Some(ActiveModal::Choice {
            title: "恢复宿主机显卡".into(),
            subtitle: "选择要从 VFIO 归还到宿主机的设备：".into(),
            options,
            selected: 0,
        });
    }

    fn open_vm_modal(&mut self) {
        let mut options = Vec::new();
        // 将设置中的 default_vm 排在最前
        let mut ordered_vms = self.snapshot.vms.vms.clone();
        if let Some(def) = &self.config.default_vm {
            ordered_vms.sort_by_key(|v| if &v.name == def { 0 } else { 1 });
        }
        for vm in &ordered_vms {
            let mark = if self.config.default_vm.as_deref() == Some(vm.name.as_str()) {
                " ★"
            } else {
                ""
            };
            options.push(ChoiceOption {
                label: format!("启动 {}{} + Looking Glass（{}）", vm.name, mark, vm.state_zh),
                action: ModalChoiceAction::ConfirmPlan(ShiftAction::StartVm {
                    vm_name: vm.name.clone(),
                    launch_lg: true,
                }),
            });
            options.push(ChoiceOption {
                label: format!("仅启动 {}{}（不开 Looking Glass）", vm.name, mark),
                action: ModalChoiceAction::ConfirmPlan(ShiftAction::StartVm {
                    vm_name: vm.name.clone(),
                    launch_lg: false,
                }),
            });
            options.push(ChoiceOption {
                label: format!("仅关闭 {}{}（优雅关机，不还原显卡）", vm.name, mark),
                action: ModalChoiceAction::ConfirmPlan(ShiftAction::StopVm {
                    vm_name: vm.name.clone(),
                    force: false,
                }),
            });
            options.push(ChoiceOption {
                label: format!("强制断电关闭 {}{}（不还原显卡）", vm.name, mark),
                action: ModalChoiceAction::ConfirmPlan(ShiftAction::StopVm {
                    vm_name: vm.name.clone(),
                    force: true,
                }),
            });
        }
        options.push(ChoiceOption {
            label: "单独打开 / 重启 Looking Glass".into(),
            action: ModalChoiceAction::ConfirmPlan(ShiftAction::LaunchLookingGlass),
        });
        options.push(ChoiceOption {
            label: "返回 / 取消".into(),
            action: ModalChoiceAction::Cancel,
        });

        self.modal = Some(ActiveModal::Choice {
            title: "虚拟机与 Looking Glass".into(),
            subtitle: "★ 为设置中的默认虚拟机（按 s 可随时切换默认 VM）：".into(),
            options,
            selected: 0,
        });
    }

    fn open_dry_run_modal(&mut self) {
        let default_vm = self
            .config
            .default_vm
            .clone()
            .or_else(|| self.snapshot.vms.vms.first().map(|v| v.name.clone()));
        let mut options = Vec::new();
        for gpu in &self.snapshot.gpus {
            let short = short_gpu_name(&gpu.name);
            options.push(ChoiceOption {
                label: format!(
                    "演练直通/踢出 [{}] {} ({})",
                    gpu.role.zh_label(),
                    short,
                    gpu.address
                ),
                action: ModalChoiceAction::DryRunAction(ShiftAction::DetachGpu {
                    pci_addr: gpu.address.clone(),
                    start_vm: if gpu.role == GpuRole::Discrete {
                        default_vm.clone()
                    } else {
                        None
                    },
                    launch_lg: gpu.role == GpuRole::Discrete && self.config.looking_glass_enabled,
                }),
            });
            options.push(ChoiceOption {
                label: format!(
                    "演练恢复 [{}] {} ({})",
                    gpu.role.zh_label(),
                    short,
                    gpu.address
                ),
                action: ModalChoiceAction::DryRunAction(ShiftAction::AttachGpu {
                    pci_addr: gpu.address.clone(),
                    stop_vm: if gpu.role == GpuRole::Discrete {
                        default_vm.clone()
                    } else {
                        None
                    },
                    force_vm_destroy: false,
                }),
            });
        }
        options.push(ChoiceOption {
            label: "返回 / 取消".into(),
            action: ModalChoiceAction::Cancel,
        });

        self.modal = Some(ActiveModal::Choice {
            title: "安全演练 (Dry-Run)".into(),
            subtitle: "按当前设置预览执行步骤（零修改、不重启桌面）：".into(),
            options,
            selected: 0,
        });
    }

    fn dispatch_choice(&mut self, action: ModalChoiceAction) {
        match action {
            ModalChoiceAction::Cancel => {}
            ModalChoiceAction::PickVmForDetach(pci_addr) => {
                let mut ordered_vms = self.snapshot.vms.vms.clone();
                if let Some(def) = &self.config.default_vm {
                    ordered_vms.sort_by_key(|v| if &v.name == def { 0 } else { 1 });
                }
                let mut options = Vec::new();
                for vm in &ordered_vms {
                    let mark = if self.config.default_vm.as_deref() == Some(vm.name.as_str()) {
                        " ★"
                    } else {
                        ""
                    };
                    options.push(ChoiceOption {
                        label: format!("是 — 启动 {}{} + Looking Glass", vm.name, mark),
                        action: ModalChoiceAction::ConfirmPlan(ShiftAction::DetachGpu {
                            pci_addr: pci_addr.clone(),
                            start_vm: Some(vm.name.clone()),
                            launch_lg: true,
                        }),
                    });
                    options.push(ChoiceOption {
                        label: format!("是 — 仅启动 {}{}（不开 Looking Glass）", vm.name, mark),
                        action: ModalChoiceAction::ConfirmPlan(ShiftAction::DetachGpu {
                            pci_addr: pci_addr.clone(),
                            start_vm: Some(vm.name.clone()),
                            launch_lg: false,
                        }),
                    });
                }
                options.push(ChoiceOption {
                    label: "否 — 仅将显卡移交给 VFIO（不启动虚拟机）".into(),
                    action: ModalChoiceAction::ConfirmPlan(ShiftAction::DetachGpu {
                        pci_addr,
                        start_vm: None,
                        launch_lg: false,
                    }),
                });
                options.push(ChoiceOption {
                    label: "返回 / 取消".into(),
                    action: ModalChoiceAction::Cancel,
                });

                self.modal = Some(ActiveModal::Choice {
                    title: "移交 VFIO 后是否启动虚拟机？".into(),
                    subtitle: "★ 为设置中的默认虚拟机，请选择完成 VFIO 绑定后的动作：".into(),
                    options,
                    selected: 0,
                });
            }
            ModalChoiceAction::ConfirmPlan(act) => match build_plan(&self.snapshot, &self.config, &act)
            {
                Ok(plan) => {
                    self.modal = Some(ActiveModal::Confirm {
                        action: act,
                        plan,
                        selected: 0,
                    });
                }
                Err(e) => self.push_log(format!("[ERROR] 生成计划失败: {e}")),
            },
            ModalChoiceAction::DryRunAction(act) => {
                match build_plan(&self.snapshot, &self.config, &act) {
                    Ok(plan) => {
                        let out = execute_plan(&plan, true, &self.config.log_file);
                        for l in out.logs {
                            self.push_log(l);
                        }
                    }
                    Err(e) => self.push_log(format!("[ERROR] 演练失败: {e}")),
                }
            }
        }
    }

    fn run_doctor_to_log(&mut self) {
        let rep = run_doctor(&self.snapshot);
        self.push_log("== 环境体检 (gpu-shift doctor) ==");
        for c in &rep.checks {
            let tag = match c.status {
                CheckStatus::Pass => "[OK]",
                CheckStatus::Warn => "[WARN]",
                CheckStatus::Fail => "[ERROR]",
            };
            self.push_log(format!("{tag} {}: {}", c.title, c.detail));
        }
        self.push_log(format!(
            "汇总: {} 通过 · {} 警告 · {} 失败",
            rep.pass_count, rep.warn_count, rep.fail_count
        ));
    }

    fn mode_badge(&self) -> (String, Color) {
        let vfio_discrete = self
            .snapshot
            .gpus
            .iter()
            .any(|g| g.role == GpuRole::Discrete && g.is_vfio());
        let vfio_igpu = self
            .snapshot
            .gpus
            .iter()
            .any(|g| g.role == GpuRole::Integrated && g.is_vfio());
        let vm_running = self.snapshot.vms.vms.iter().any(|v| v.state == "running");

        if vfio_discrete && vm_running {
            ("● 独显直通中 · VM 运行".into(), rgb(self.theme.green))
        } else if vfio_discrete {
            ("● 独显直通中 (VFIO)".into(), rgb(self.theme.green))
        } else if vfio_igpu {
            ("● 仅独显模式 · 核显已踢出".into(), rgb(self.theme.yellow))
        } else if self.snapshot.gpus.len() >= 2 {
            ("● 宿主机多显模式".into(), rgb(self.theme.primary))
        } else {
            ("● 单显模式".into(), rgb(self.theme.primary))
        }
    }

    pub fn draw(&self, f: &mut Frame) {
        let area = f.area();
        let bg_block = Block::default()
            .style(Style::default().bg(rgb(self.theme.bg)).fg(rgb(self.theme.fg)));
        f.render_widget(bg_block, area);

        let outer = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([
                Constraint::Length(2),
                Constraint::Length((self.snapshot.gpus.len().max(2) as u16) + 3),
                Constraint::Length(14),
                Constraint::Min(5),
                Constraint::Length(1),
            ])
            .split(area);

        self.draw_topbar(f, outer[0]);
        self.draw_status_card(f, outer[1]);
        self.draw_menu_card(f, outer[2]);
        self.draw_log_card(f, outer[3]);
        self.draw_footer(f, outer[4]);

        if let Some(modal) = &self.modal {
            self.draw_modal(f, area, modal);
        }
    }

    fn draw_topbar(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Length(28)])
            .split(area);

        let gpu_summary: Vec<String> = self
            .snapshot
            .gpus
            .iter()
            .map(|g| short_gpu_name(&g.name))
            .collect();
        let subtitle = if gpu_summary.is_empty() {
            "未检测到 GPU".to_string()
        } else {
            gpu_summary.join(" · ")
        };

        let left = Paragraph::new(Line::from(vec![
            Span::styled(
                "◆ ",
                Style::default()
                    .fg(rgb(self.theme.primary))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "gpu-shift",
                Style::default()
                    .fg(rgb(self.theme.fg))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {subtitle}"),
                Style::default().fg(rgb(self.theme.fg_muted)),
            ),
        ]));
        f.render_widget(left, chunks[0]);

        let (badge_text, badge_color) = self.mode_badge();
        let right = Paragraph::new(Line::from(Span::styled(
            format!(" {badge_text} "),
            Style::default()
                .fg(badge_color)
                .bg(rgb(self.theme.surface_high))
                .add_modifier(Modifier::BOLD),
        )))
        .alignment(Alignment::Right);
        f.render_widget(right, chunks[1]);
    }

    fn draw_status_card(&self, f: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                " 硬件与桌面状态 ",
                Style::default()
                    .fg(rgb(self.theme.primary))
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(rgb(self.theme.outline)))
            .style(Style::default().bg(rgb(self.theme.surface)));

        let inner = block.inner(area);
        f.render_widget(block, area);

        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(inner);

        let mut left_lines = Vec::new();
        for gpu in &self.snapshot.gpus {
            let drv_color = match gpu.driver.as_deref() {
                Some("vfio-pci") => rgb(self.theme.green),
                Some("nvidia") | Some("amdgpu") | Some("i915") | Some("xe") => {
                    rgb(self.theme.yellow)
                }
                _ => rgb(self.theme.error),
            };
            let user_span = if gpu.users.is_empty() {
                Span::styled("无占用", Style::default().fg(rgb(self.theme.green)))
            } else {
                Span::styled(
                    format!("{} 进程", gpu.users.len()),
                    Style::default().fg(rgb(self.theme.error)),
                )
            };
            left_lines.push(Line::from(vec![
                Span::styled(
                    format!("[{}] ", gpu.role.zh_label()),
                    Style::default().fg(rgb(self.theme.fg_muted)),
                ),
                Span::styled(
                    format!("{} ", short_gpu_name(&gpu.name)),
                    Style::default().fg(rgb(self.theme.fg)),
                ),
                Span::styled(
                    format!("{} ", gpu.driver_display()),
                    Style::default().fg(drv_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled("· ", Style::default().fg(rgb(self.theme.fg_muted))),
                user_span,
            ]));
        }
        if left_lines.is_empty() {
            left_lines.push(Line::from(Span::styled(
                "未探测到显卡设备",
                Style::default().fg(rgb(self.theme.error)),
            )));
        }
        f.render_widget(Paragraph::new(left_lines), cols[0]);

        let vm_text = match &self.config.default_vm {
            Some(def) => {
                let state = self
                    .snapshot
                    .vms
                    .vms
                    .iter()
                    .find(|v| &v.name == def)
                    .map(|v| v.state_zh.as_str())
                    .unwrap_or("未找到");
                format!("{def} ({state}) · 共 {} 台", self.snapshot.vms.vms.len())
            }
            None => format!("未设默认 · 共 {} 台", self.snapshot.vms.vms.len()),
        };
        let kvmfr_color = if self.snapshot.vms.kvmfr_exists {
            rgb(self.theme.green)
        } else {
            rgb(self.theme.yellow)
        };
        let lg_txt = if self.snapshot.vms.looking_glass_running {
            "运行中"
        } else {
            "未运行"
        };
        let right_lines = vec![
            Line::from(vec![
                Span::styled("默认 VM  ", Style::default().fg(rgb(self.theme.fg_muted))),
                Span::styled(vm_text, Style::default().fg(rgb(self.theme.fg))),
            ]),
            Line::from(vec![
                Span::styled("L. Glass ", Style::default().fg(rgb(self.theme.fg_muted))),
                Span::styled(lg_txt, Style::default().fg(rgb(self.theme.fg))),
                Span::styled(" · KVMFR ", Style::default().fg(rgb(self.theme.fg_muted))),
                Span::styled(
                    if self.snapshot.vms.kvmfr_exists {
                        "就绪"
                    } else {
                        "缺失"
                    },
                    Style::default().fg(kvmfr_color),
                ),
            ]),
            Line::from(vec![
                Span::styled("合成器   ", Style::default().fg(rgb(self.theme.fg_muted))),
                Span::styled(
                    self.config.compositor.label(),
                    Style::default().fg(rgb(self.theme.primary)),
                ),
                Span::styled(
                    self.snapshot
                        .compositor
                        .live_render_node
                        .as_deref()
                        .map(|n| format!(" · {n}"))
                        .unwrap_or_default(),
                    Style::default().fg(rgb(self.theme.fg_muted)),
                ),
            ]),
        ];
        f.render_widget(Paragraph::new(right_lines), cols[1]);
    }

    fn draw_menu_card(&self, f: &mut Frame, area: Rect) {
        let block = Block::default()
            .title(Span::styled(
                " 操作向导 ",
                Style::default()
                    .fg(rgb(self.theme.primary))
                    .add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(rgb(self.theme.outline)))
            .style(Style::default().bg(rgb(self.theme.surface)));

        let items: Vec<ListItem> = MENU_ITEMS
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let is_sel = idx == self.menu_idx;
                let bar = if is_sel { "▎ " } else { "  " };
                let bar_style = if is_sel {
                    Style::default().fg(rgb(self.theme.primary))
                } else {
                    Style::default().fg(rgb(self.theme.surface))
                };
                let title_style = if is_sel {
                    Style::default()
                        .fg(rgb(self.theme.sel_fg))
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(rgb(self.theme.fg))
                        .add_modifier(Modifier::BOLD)
                };
                let desc_style = if is_sel {
                    Style::default().fg(rgb(self.theme.sel_fg))
                } else {
                    Style::default().fg(rgb(self.theme.fg_muted))
                };
                let mut li = ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(bar, bar_style),
                        Span::styled(format!("{}  {}", item.icon, item.title), title_style),
                    ]),
                    Line::from(vec![
                        Span::styled(bar, bar_style),
                        Span::styled(format!("   {}", item.desc), desc_style),
                    ]),
                ]);
                if is_sel {
                    li = li.style(Style::default().bg(rgb(self.theme.sel_bg)));
                }
                li
            })
            .collect();

        self.menu_inner.set(block.inner(area));
        let mut state = ListState::default();
        state.select(Some(self.menu_idx));
        let list = List::new(items).block(block);
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_log_card(&self, f: &mut Frame, area: Rect) {
        let title_text = match &self.task_progress {
            Some(tp) if tp.status == TaskStatus::Running => " 任务执行进度 & 实时日志 ",
            Some(_) => " 最近任务进度 & 实时日志 ",
            None => " 实时日志与演练输出 ",
        };
        let block = Block::default()
            .title(Span::styled(
                title_text,
                Style::default().fg(rgb(self.theme.fg_muted)),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(rgb(self.theme.outline)))
            .style(Style::default().bg(rgb(self.theme.surface_low)));

        let inner = block.inner(area);
        f.render_widget(block, area);

        let log_area = if let Some(tp) = &self.task_progress {
            if inner.height >= 4 {
                let split = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)])
                    .split(inner);

                let (icon, accent, status_label) = match tp.status {
                    TaskStatus::Running => {
                        let frame_idx = (tp.started_at.elapsed().as_millis() / 120) as usize
                            % SPINNER_FRAMES.len();
                        (SPINNER_FRAMES[frame_idx], rgb(self.theme.primary), "执行中")
                    }
                    TaskStatus::Succeeded => ("✓", rgb(self.theme.green), "已完成"),
                    TaskStatus::Failed => ("✗", rgb(self.theme.error), "已中止"),
                };

                let header_cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Min(10), Constraint::Length(14)])
                    .split(split[0]);
                let step_info = if tp.current_step > 0 {
                    format!(
                        "{} {} · [{}/{}] {}",
                        icon, status_label, tp.current_step, tp.total_steps, tp.step_desc
                    )
                } else {
                    format!("{} {} · {} — {}", icon, status_label, tp.title, tp.step_desc)
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        step_info,
                        Style::default().fg(accent).add_modifier(Modifier::BOLD),
                    ))),
                    header_cols[0],
                );
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        format!("耗时 {}s", tp.elapsed_secs()),
                        Style::default().fg(rgb(self.theme.fg_muted)),
                    )))
                    .alignment(Alignment::Right),
                    header_cols[1],
                );

                let ratio = tp.ratio();
                let pct = (ratio * 100.0).round() as u16;
                let gauge = Gauge::default()
                    .gauge_style(
                        Style::default()
                            .fg(accent)
                            .bg(rgb(self.theme.surface))
                            .add_modifier(Modifier::BOLD),
                    )
                    .ratio(ratio)
                    .label(format!("{pct}% ({}/{})", tp.current_step, tp.total_steps));
                f.render_widget(gauge, split[1]);
                split[2]
            } else {
                inner
            }
        } else {
            inner
        };

        let max_rows = log_area.height as usize;
        let start = self.logs.len().saturating_sub(max_rows);
        let lines: Vec<Line> = self.logs[start..]
            .iter()
            .map(|l| colorize_log_line(l, &self.theme))
            .collect();

        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        f.render_widget(para, log_area);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(20), Constraint::Length(22)])
            .split(area);

        let key_style = Style::default()
            .fg(rgb(self.theme.primary))
            .add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(rgb(self.theme.fg_muted));

        let left = Paragraph::new(Line::from(vec![
            Span::styled("j/k", key_style),
            Span::styled(" 移动  ", dim),
            Span::styled("Enter", key_style),
            Span::styled(" 执行  ", dim),
            Span::styled("s", key_style),
            Span::styled(" 设置  ", dim),
            Span::styled("d", key_style),
            Span::styled(" 体检  ", dim),
            Span::styled("r", key_style),
            Span::styled(" 刷新  ", dim),
            Span::styled("q", key_style),
            Span::styled(" 退出", dim),
        ]));
        f.render_widget(left, chunks[0]);

        let right = Paragraph::new(Line::from(Span::styled(
            format!("主题: {}", self.theme.source),
            dim,
        )))
        .alignment(Alignment::Right);
        f.render_widget(right, chunks[1]);
    }

    fn draw_modal(&self, f: &mut Frame, full: Rect, modal: &ActiveModal) {
        let popup = centered_rect(76, 62, full);
        self.modal_outer.set(popup);
        f.render_widget(Clear, popup);

        match modal {
            ActiveModal::Choice {
                title,
                subtitle,
                options,
                selected,
            } => {
                let block = Block::default()
                    .title(Span::styled(
                        format!(" ◆ {title} "),
                        Style::default()
                            .fg(rgb(self.theme.primary))
                            .add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(rgb(self.theme.primary)))
                    .style(Style::default().bg(rgb(self.theme.surface_high)));
                let inner = block.inner(popup);
                f.render_widget(block, popup);

                let rows = Layout::default()
                    .direction(Direction::Vertical)
                    .margin(1)
                    .constraints([
                        Constraint::Length(2),
                        Constraint::Min(3),
                        Constraint::Length(1),
                    ])
                    .split(inner);

                f.render_widget(
                    Paragraph::new(subtitle.as_str())
                        .style(Style::default().fg(rgb(self.theme.fg_muted))),
                    rows[0],
                );

                let items: Vec<ListItem> = options
                    .iter()
                    .enumerate()
                    .map(|(i, opt)| {
                        let is_sel = i == *selected;
                        let prefix = if is_sel { "▎ " } else { "  " };
                        let style = if is_sel {
                            Style::default()
                                .bg(rgb(self.theme.sel_bg))
                                .fg(rgb(self.theme.sel_fg))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(rgb(self.theme.fg))
                        };
                        ListItem::new(Line::from(format!("{prefix}{}", opt.label))).style(style)
                    })
                    .collect();
                let mut st = ListState::default();
                st.select(Some(*selected));
                self.modal_list_area.set(rows[1]);
                f.render_stateful_widget(List::new(items), rows[1], &mut st);

                f.render_widget(
                    Paragraph::new("j/k 移动   Enter 选择   Esc 返回")
                        .style(Style::default().fg(rgb(self.theme.fg_muted))),
                    rows[2],
                );
            }
            ActiveModal::Confirm { plan, selected, .. } => {
                let block = Block::default()
                    .title(Span::styled(
                        " ◆ 确认执行计划 ",
                        Style::default()
                            .fg(rgb(self.theme.primary))
                            .add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(rgb(self.theme.primary)))
                    .style(Style::default().bg(rgb(self.theme.surface_high)));
                let inner = block.inner(popup);
                f.render_widget(block, popup);

                let rows = Layout::default()
                    .direction(Direction::Vertical)
                    .margin(1)
                    .constraints([
                        Constraint::Min(4),
                        Constraint::Length(4),
                        Constraint::Length(1),
                    ])
                    .split(inner);

                let mut body = vec![Line::from(Span::styled(
                    plan.summary.as_str(),
                    Style::default()
                        .fg(rgb(self.theme.fg))
                        .add_modifier(Modifier::BOLD),
                ))];
                for w in &plan.warnings {
                    body.push(Line::from(Span::styled(
                        format!("! {w}"),
                        Style::default().fg(rgb(self.theme.yellow)),
                    )));
                }
                for (i, step) in plan.steps.iter().take(6).enumerate() {
                    body.push(Line::from(Span::styled(
                        format!("  {}. {}", i + 1, step.description()),
                        Style::default().fg(rgb(self.theme.fg_muted)),
                    )));
                }
                if plan.steps.len() > 6 {
                    body.push(Line::from(Span::styled(
                        format!("  … 共 {} 步", plan.steps.len()),
                        Style::default().fg(rgb(self.theme.fg_muted)),
                    )));
                }
                f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), rows[0]);

                let exec_label = if plan.should_detach_systemd {
                    "确认实际执行（通过 systemd-run 后台脱离运行）"
                } else {
                    "确认实际执行"
                };
                let choices = [
                    "安全演练 (Dry-Run) — 仅输出每步日志，不改动系统",
                    exec_label,
                    "取消返回",
                ];
                let items: Vec<ListItem> = choices
                    .iter()
                    .enumerate()
                    .map(|(i, label)| {
                        let is_sel = i == *selected;
                        let prefix = if is_sel { "▎ " } else { "  " };
                        let style = if is_sel {
                            Style::default()
                                .bg(rgb(self.theme.sel_bg))
                                .fg(rgb(self.theme.sel_fg))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(rgb(self.theme.fg))
                        };
                        ListItem::new(Line::from(format!("{prefix}{label}"))).style(style)
                    })
                    .collect();
                let mut st = ListState::default();
                st.select(Some(*selected));
                self.modal_list_area.set(rows[1]);
                f.render_stateful_widget(List::new(items), rows[1], &mut st);

                f.render_widget(
                    Paragraph::new("j/k 选择   Enter 确认   Esc 取消")
                        .style(Style::default().fg(rgb(self.theme.fg_muted))),
                    rows[2],
                );
            }
            ActiveModal::Settings { selected, dirty } => {
                let title_suffix = if *dirty { " (未保存)" } else { "" };
                let block = Block::default()
                    .title(Span::styled(
                        format!(" ⚙ 设置{title_suffix} "),
                        Style::default()
                            .fg(rgb(self.theme.primary))
                            .add_modifier(Modifier::BOLD),
                    ))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(rgb(self.theme.primary)))
                    .style(Style::default().bg(rgb(self.theme.surface_high)));
                let inner = block.inner(popup);
                f.render_widget(block, popup);

                let rows = Layout::default()
                    .direction(Direction::Vertical)
                    .margin(1)
                    .constraints([
                        Constraint::Length(2),
                        Constraint::Min(8),
                        Constraint::Length(1),
                    ])
                    .split(inner);

                f.render_widget(
                    Paragraph::new(format!(
                        "配置文件: {}（按 ←/→ 或 Enter 切换选项）",
                        AppConfig::default_path().display()
                    ))
                    .style(Style::default().fg(rgb(self.theme.fg_muted))),
                    rows[0],
                );

                let vm_val = self
                    .config
                    .default_vm
                    .as_deref()
                    .unwrap_or("每次询问（无默认）")
                    .to_string();
                let guest_val = self.describe_gpu_opt(self.config.guest_gpu.as_deref());
                let host_val = self.describe_gpu_opt(self.config.host_gpu.as_deref());

                let entries = [
                    format!("默认虚拟机           :  < {vm_val} >"),
                    format!("默认直通显卡 (Guest) :  < {guest_val} >"),
                    format!("默认宿主显卡 (Host)  :  < {host_val} >"),
                    format!("桌面合成器适配       :  < {} >", self.config.compositor.label()),
                    format!(
                        "默认联动 Looking Glass:  [{}]",
                        if self.config.looking_glass_enabled { "开启" } else { "关闭" }
                    ),
                    format!(
                        "自动挂摘 VM hostdev  :  [{}]",
                        if self.config.auto_manage_hostdev { "开启" } else { "关闭" }
                    ),
                    format!(
                        "systemd-run 后台脱离 :  [{}]",
                        if self.config.detach_via_systemd { "开启" } else { "关闭" }
                    ),
                    "✓ 保存设置到 config.toml 并返回".to_string(),
                ];

                let items: Vec<ListItem> = entries
                    .iter()
                    .enumerate()
                    .map(|(i, text)| {
                        let is_sel = i == *selected;
                        let prefix = if is_sel { "▎ " } else { "  " };
                        let style = if is_sel {
                            Style::default()
                                .bg(rgb(self.theme.sel_bg))
                                .fg(rgb(self.theme.sel_fg))
                                .add_modifier(Modifier::BOLD)
                        } else if i == 7 {
                            Style::default()
                                .fg(rgb(self.theme.green))
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(rgb(self.theme.fg))
                        };
                        ListItem::new(Line::from(format!("{prefix}{text}"))).style(style)
                    })
                    .collect();
                let mut st = ListState::default();
                st.select(Some(*selected));
                self.modal_list_area.set(rows[1]);
                f.render_stateful_widget(List::new(items), rows[1], &mut st);

                f.render_widget(
                    Paragraph::new("j/k 移动   ←/→/Enter 切换   Esc 关闭")
                        .style(Style::default().fg(rgb(self.theme.fg_muted))),
                    rows[2],
                );
            }
        }
    }

    fn describe_gpu_opt(&self, addr: Option<&str>) -> String {
        let Some(a) = addr else {
            return "自动判断".into();
        };
        if let Some(gpu) = self.snapshot.gpus.iter().find(|g| g.address == a) {
            format!("{} ({})", short_gpu_name(&gpu.name), gpu.address)
        } else {
            a.to_string()
        }
    }
}

fn step_index(cur: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if forward {
        (cur + 1) % len
    } else if cur == 0 {
        len - 1
    } else {
        cur - 1
    }
}

fn action_to_cli_args(action: &ShiftAction) -> Vec<String> {
    match action {
        ShiftAction::DetachGpu {
            pci_addr,
            start_vm,
            launch_lg,
        } => {
            let mut args = vec!["detach".into(), pci_addr.clone()];
            if let Some(vm) = start_vm {
                args.push("--vm".into());
                args.push(vm.clone());
            }
            if *launch_lg {
                args.push("--lg".into());
            }
            args
        }
        ShiftAction::AttachGpu {
            pci_addr,
            stop_vm,
            force_vm_destroy,
        } => {
            let mut args = vec!["attach".into(), pci_addr.clone()];
            if let Some(vm) = stop_vm {
                args.push("--vm".into());
                args.push(vm.clone());
            }
            if *force_vm_destroy {
                args.push("--force".into());
            }
            args
        }
        ShiftAction::StartVm { vm_name, launch_lg } => {
            let mut args = vec!["vm".into(), vm_name.clone()];
            if *launch_lg {
                args.push("--lg".into());
            }
            args
        }
        ShiftAction::StopVm { vm_name, force } => {
            let mut args = vec!["vm".into(), vm_name.clone(), "--stop".into()];
            if *force {
                args.push("--force".into());
            }
            args
        }
        ShiftAction::LaunchLookingGlass => vec!["lg".into()],
        ShiftAction::BootReset => vec!["boot-reset".into()],
    }
}

fn colorize_log_line<'a>(line: &'a str, theme: &DmsTheme) -> Line<'a> {
    if line.starts_with("==") && line.ends_with("==") {
        Line::from(Span::styled(
            line,
            Style::default()
                .fg(rgb(theme.primary))
                .add_modifier(Modifier::BOLD),
        ))
    } else if line.contains("[ERROR]") || line.contains("失败") {
        Line::from(Span::styled(line, Style::default().fg(rgb(theme.error))))
    } else if line.contains("[WARN]") || line.contains("警告") {
        Line::from(Span::styled(line, Style::default().fg(rgb(theme.yellow))))
    } else if line.contains("[OK]") || line.contains("[DRY-RUN") || line.contains("rc=0") {
        Line::from(Span::styled(line, Style::default().fg(rgb(theme.green))))
    } else if line.contains("[INFO]") {
        Line::from(Span::styled(line, Style::default().fg(rgb(theme.primary))))
    } else {
        Line::from(Span::styled(line, Style::default().fg(rgb(theme.fg))))
    }
}

fn short_gpu_name(name: &str) -> String {
    if let Some(start) = name.rfind('[') {
        if let Some(end) = name[start + 1..].find(']') {
            let inner = &name[start + 1..start + 1 + end];
            if !inner.is_empty() {
                return inner.to_string();
            }
        }
    }
    name.chars().take(28).collect()
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}

pub fn run_tui() -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new();
    let res = run_event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    res
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut TuiApp,
) -> io::Result<()> {
    while !app.should_quit {
        terminal.draw(|f| app.draw(f))?;

        app.poll_bg_task();
        if app.last_log_poll.elapsed() >= Duration::from_millis(400) {
            app.poll_log_file();
        }
        if app.last_refresh.elapsed() >= Duration::from_secs(3) && app.modal.is_none() {
            app.refresh();
        }

        if event::poll(Duration::from_millis(120))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    app.handle_key(key.code, key.modifiers);
                }
                Event::Mouse(mouse) => {
                    app.handle_mouse(mouse);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn test_headless_tui_wizard_and_settings() {
        let mut app = TuiApp::new();
        let backend = TestBackend::new(112, 38);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| app.draw(f)).unwrap();

        // 打开设置弹窗（按 s）并切换默认虚拟机与开关
        app.handle_key(KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(matches!(app.modal, Some(ActiveModal::Settings { .. })));
        terminal.draw(|f| app.draw(f)).unwrap();

        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        terminal.draw(|f| app.draw(f)).unwrap();

        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.modal.is_none());

        // 打开向导 1 -> 返回
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.modal, Some(ActiveModal::Choice { .. })));
        terminal.draw(|f| app.draw(f)).unwrap();

        app.handle_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.modal.is_none());

        // 鼠标左键点击第 6 项（设置），再点击弹窗外关闭
        let menu_r = app.menu_inner.get();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: menu_r.x + 2,
            row: menu_r.y + 10, // 第 6 项 (index 5 * 2)
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(app.modal, Some(ActiveModal::Settings { .. })));
        terminal.draw(|f| app.draw(f)).unwrap();

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.modal.is_none());
    }

    #[test]
    fn test_task_progress_parsing_and_render() {
        assert_eq!(
            parse_step_progress_line("[3/10] 解绑 0000:01:00.0 的当前驱动 (nvidia)"),
            Some((3, 10, "解绑 0000:01:00.0 的当前驱动 (nvidia)".into()))
        );
        assert_eq!(parse_step_progress_line("[DRY-RUN 1/5] 测试"), None);
        assert_eq!(parse_step_progress_line("[INFO] 普通日志"), None);

        let mut app = TuiApp::new();
        app.update_progress_from_log_line("[2/5] 卸载 NVIDIA 内核模块");
        assert!(matches!(
            app.task_progress.as_ref().map(|t| (&t.status, t.current_step, t.total_steps)),
            Some((TaskStatus::Running, 2, 5))
        ));

        let backend = TestBackend::new(112, 38);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();

        app.update_progress_from_log_line("== 操作完成 (rc=0) ==");
        assert!(matches!(
            app.task_progress.as_ref().map(|t| (&t.status, t.current_step, t.total_steps)),
            Some((TaskStatus::Succeeded, 5, 5))
        ));
        terminal.draw(|f| app.draw(f)).unwrap();
    }
}
