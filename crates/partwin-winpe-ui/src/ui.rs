use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use partwin_core::offline::{OfflineProgress, OfflineQueue, OfflineState, find_agent_queue_path};
use partwin_core::plan::CancelToken;
use windows_sys::Win32::Foundation::{COLORREF, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HDC, IntersectClipRect, InvalidateRect, RestoreDC,
    SRCCOPY, SaveDC,
};
use windows_sys::Win32::UI::Controls::{SetScrollInfo, ShowScrollBar};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SB_VERT, SCROLLINFO, SIF_PAGE, SIF_POS, SIF_RANGE,
};

use crate::draw::{self, ButtonKind, Fonts, text_left_color};
use crate::i18n::{Lang, Strings, sfmt, strings, system_language};
use crate::ops::{self, DiskView, PartitionView, Scheme, format_signed, format_size};

pub const TIMER_WORKER: usize = 1;

pub struct WorkerState {
    pub done: bool,
    pub outcome: Option<Result<String, String>>,
    pub completed_ids: Vec<u64>,
    pub direct: bool,
    pub log: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Refresh,
    Reboot,
    Diagnostics,
    RestoreBackup,
    Create(u32),
    FormatDisk { disk_index: u32, scheme: Scheme },
    RepairBoot(u32),
    Convert { disk_index: u32, target: Scheme },
    CloneDisk(u32),
    BackupDisk(u32),
    Resize,
    Move,
    Clone,
    Backup,
    Edit,
    FormatFs,
    Label,
    Letter,
    Delete,
    ApplyQueue,
    CancelApply,
    DiscardQueue,
    RemoveQueue(u64),
}

pub fn is_header_action(action: Action) -> bool {
    matches!(
        action,
        Action::Refresh | Action::Reboot | Action::Diagnostics | Action::RestoreBackup
    )
}

#[derive(Clone, Copy)]
pub struct ButtonHit {
    pub rect: RECT,
    pub action: Action,
    pub enabled: bool,
    pub kind: ButtonKind,
}

#[derive(Clone, Copy)]
pub struct SegmentHit {
    pub rect: RECT,
    pub disk_index: u32,
    pub partition_number: u32,
    pub draggable: bool,
    pub track_rect: RECT,
}

#[derive(Clone)]
pub enum BarVisualKind {
    Free { offset_bytes: u64, size_bytes: u64 },
    Partition { number: u32 },
}

#[derive(Clone)]
pub struct BarVisual {
    pub rect: RECT,
    pub kind: BarVisualKind,
    pub is_logical: bool,
}

pub struct DiskGeom {
    pub disk_index: u32,
    pub panel: RECT,
    pub bar: RECT,
    pub partition_panel: RECT,
    pub selected: Option<u32>,
    pub bars: Vec<BarVisual>,
}

pub struct LayoutState {
    pub viewport: RECT,
    pub content_height: i32,
    pub status_rect: RECT,
    pub disks: Vec<DiskGeom>,
    pub queue_panel: RECT,
    pub queue_entries_y: i32,
    pub queue_entry_heights: Vec<i32>,
    pub buttons: Vec<ButtonHit>,
    pub segments: Vec<SegmentHit>,
}

impl LayoutState {
    pub fn empty() -> Self {
        let zero = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        Self {
            viewport: zero,
            content_height: 0,
            status_rect: zero,
            disks: Vec::new(),
            queue_panel: zero,
            queue_entries_y: 0,
            queue_entry_heights: Vec::new(),
            buttons: Vec::new(),
            segments: Vec::new(),
        }
    }
}

pub struct DragState {
    pub disk_index: u32,
    pub partition_number: u32,
    pub start_x: i32,
    pub origin_offset: u64,
    pub disk_size_bytes: u64,
    pub min_delta: i64,
    pub max_delta: i64,
    pub track_width: i32,
    pub delta_bytes: i64,
}

pub struct AppState {
    pub lang: Lang,
    pub hwnd: HWND,
    pub fonts: Option<Fonts>,
    pub disks: Vec<DiskView>,
    pub selected: Option<(u32, u32)>,
    pub queue: OfflineQueue,
    pub queue_path: PathBuf,
    pub layout: LayoutState,
    pub scroll: i32,
    pub max_scroll: i32,
    pub client_width: i32,
    pub client_height: i32,
    pub drag: Option<DragState>,
    pub busy: bool,
    pub worker: Option<Arc<Mutex<WorkerState>>>,
    pub status: String,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub hover: Option<Action>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub cancel_token: Option<CancelToken>,
    pub progress: Option<OfflineProgress>,
}

impl AppState {
    pub fn new() -> Self {
        let lang = system_language();
        let status = strings(lang).ready.to_string();
        Self {
            lang,
            hwnd: std::ptr::null_mut(),
            fonts: None,
            disks: Vec::new(),
            selected: None,
            queue: OfflineQueue::default(),
            queue_path: gui_queue_path(),
            layout: LayoutState::empty(),
            scroll: 0,
            max_scroll: 0,
            client_width: 1000,
            client_height: 700,
            drag: None,
            busy: false,
            worker: None,
            status,
            error: None,
            notice: None,
            hover: None,
            cancel_flag: None,
            cancel_token: None,
            progress: None,
        }
    }

    pub fn s(&self) -> &'static Strings {
        strings(self.lang)
    }

    pub fn init(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        self.fonts = Some(Fonts::new());
        match OfflineQueue::load(&self.queue_path) {
            Ok(queue) => self.queue = queue,
            Err(err) => {
                self.error = Some(sfmt(self.s().status_queue_load_error, &[err.to_string()]));
            }
        }
        self.refresh_disks(false);
    }

    pub fn on_destroy(&mut self) {
        if let Some(fonts) = self.fonts.take() {
            fonts.destroy();
        }
    }

    pub fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, std::ptr::null(), 0);
            }
        }
    }

    pub fn displayed_partitions(&self, disk: &DiskView) -> Vec<PartitionView> {
        let pending: Vec<(u32, i64)> = if let Some(reference) = &disk.reference {
            self.queue
                .operations
                .iter()
                .filter_map(|entry| {
                    if !matches!(entry.state, OfflineState::Pending | OfflineState::Running) {
                        return None;
                    }
                    match &entry.operation {
                        partwin_core::offline::OfflineOperation::MovePartition {
                            disk: op_disk,
                            partition,
                            delta_bytes,
                        } if op_disk == reference => {
                            if let Some(drag) = &self.drag
                                && drag.disk_index == disk.index
                                && drag.partition_number == *partition
                            {
                                return None;
                            }
                            Some((*partition, *delta_bytes))
                        }
                        _ => None,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut parts = ops::apply_pending_moves(disk, &pending);
        if let Some(drag) = &self.drag
            && drag.disk_index == disk.index
            && let Some(part) = parts
                .iter_mut()
                .find(|part| part.number == drag.partition_number)
        {
            let shifted = drag.origin_offset as i128 + drag.delta_bytes as i128;
            part.offset_bytes = shifted.clamp(0, disk.size_bytes as i128) as u64;
        }
        parts.sort_by_key(|part| part.offset_bytes);
        parts
    }

    pub fn relayout(&mut self) {
        if self.hwnd.is_null() || self.client_width <= 0 || self.client_height <= 0 {
            return;
        }
        let mut layout = self.compute_layout();
        let viewport_height = (layout.viewport.bottom - layout.viewport.top).max(1);
        let mut max_scroll = (layout.content_height - viewport_height).max(0);
        if self.scroll > max_scroll {
            self.scroll = max_scroll;
            layout = self.compute_layout();
            let viewport_height = (layout.viewport.bottom - layout.viewport.top).max(1);
            max_scroll = (layout.content_height - viewport_height).max(0);
        }
        if self.scroll < 0 {
            self.scroll = 0;
        }
        self.max_scroll = max_scroll;
        self.layout = layout;
        self.sync_scrollbar();
    }

    pub fn sync_scrollbar(&self) {
        if self.hwnd.is_null() {
            return;
        }
        let viewport_height = (self.layout.viewport.bottom - self.layout.viewport.top).max(1);
        let info = SCROLLINFO {
            cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
            fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
            nMin: 0,
            nMax: (self.layout.content_height - 1).max(0),
            nPage: viewport_height as u32,
            nPos: self.scroll,
            nTrackPos: 0,
        };
        unsafe {
            SetScrollInfo(self.hwnd, SB_VERT, &info, 1);
            ShowScrollBar(self.hwnd, SB_VERT, i32::from(self.max_scroll > 0));
        }
    }

    fn compute_layout(&self) -> LayoutState {
        let _ = self.s();
        let width = self.client_width;
        let height = self.client_height;
        let mut buttons: Vec<ButtonHit> = Vec::new();
        let mut segments: Vec<SegmentHit> = Vec::new();

        let reboot_width = 104;
        let refresh_width = 104;
        let diagnostics_width = 126;
        let restore_width = 152;
        let gap = 6;
        let reboot_left = width - 24 - reboot_width;
        let refresh_left = reboot_left - gap - refresh_width;
        let diagnostics_left = refresh_left - gap - diagnostics_width;
        let restore_left = diagnostics_left - gap - restore_width;
        for (left, button_width, action) in [
            (restore_left, restore_width, Action::RestoreBackup),
            (diagnostics_left, diagnostics_width, Action::Diagnostics),
            (refresh_left, refresh_width, Action::Refresh),
            (reboot_left, reboot_width, Action::Reboot),
        ] {
            buttons.push(ButtonHit {
                rect: RECT {
                    left,
                    top: 16,
                    right: left + button_width,
                    bottom: 48,
                },
                action,
                enabled: !self.busy,
                kind: ButtonKind::Normal,
            });
        }

        let status_rect = RECT {
            left: 24,
            top: 62,
            right: width - 24,
            bottom: 96,
        };
        let viewport = RECT {
            left: 0,
            top: 104,
            right: width,
            bottom: height,
        };

        let mut y = viewport.top - self.scroll;
        let mut disks_geom: Vec<DiskGeom> = Vec::new();
        if self.disks.is_empty() {
            y += 34;
        } else {
            for disk in &self.disks {
                let panel_left = 24;
                let panel_right = width - 24;
                let selected = self
                    .selected
                    .filter(|(disk_index, _)| *disk_index == disk.index)
                    .and_then(|(_, number)| disk.partition(number).map(|part| (number, part)));
                let selected_number = selected.map(|(number, _)| number);
                let panel_top = y;
                let panel_height = if selected_number.is_some() { 290 } else { 240 };
                let panel_bottom = panel_top + panel_height;
                let panel = RECT {
                    left: panel_left,
                    top: panel_top,
                    right: panel_right,
                    bottom: panel_bottom,
                };

                let actions_top = panel_top + 58;
                let has_ref = disk.reference.is_some() && !self.busy;
                let mut action_x = panel_left + 16;
                let mut add_disk_button =
                    |width: i32, action: Action, enabled: bool, kind: ButtonKind| {
                        buttons.push(ButtonHit {
                            rect: RECT {
                                left: action_x,
                                top: actions_top,
                                right: action_x + width,
                                bottom: actions_top + 28,
                            },
                            action,
                            enabled,
                            kind,
                        });
                        action_x += width + 4;
                    };
                add_disk_button(
                    116,
                    Action::Create(disk.index),
                    has_ref,
                    ButtonKind::Primary,
                );
                add_disk_button(
                    108,
                    Action::FormatDisk {
                        disk_index: disk.index,
                        scheme: Scheme::Gpt,
                    },
                    has_ref,
                    ButtonKind::Normal,
                );
                add_disk_button(
                    108,
                    Action::FormatDisk {
                        disk_index: disk.index,
                        scheme: Scheme::Mbr,
                    },
                    has_ref,
                    ButtonKind::Normal,
                );
                if disk.scheme != Scheme::Unknown {
                    let target = if disk.scheme == Scheme::Gpt {
                        Scheme::Mbr
                    } else {
                        Scheme::Gpt
                    };
                    add_disk_button(
                        126,
                        Action::Convert {
                            disk_index: disk.index,
                            target,
                        },
                        has_ref,
                        ButtonKind::Normal,
                    );
                }
                add_disk_button(
                    100,
                    Action::CloneDisk(disk.index),
                    has_ref,
                    ButtonKind::Normal,
                );
                add_disk_button(
                    104,
                    Action::BackupDisk(disk.index),
                    has_ref,
                    ButtonKind::Normal,
                );
                add_disk_button(
                    108,
                    Action::RepairBoot(disk.index),
                    has_ref && disk.scheme != Scheme::Unknown,
                    ButtonKind::Normal,
                );

                let bar = RECT {
                    left: panel_left + 16,
                    top: panel_top + 98,
                    right: panel_right - 16,
                    bottom: panel_top + 162,
                };
                let displayed = self.displayed_partitions(disk);
                let bars = build_bar_visuals(disk, &displayed, bar, self.busy, &mut segments);

                let partition_top = panel_top + 190;
                let partition_height = if selected_number.is_some() { 86 } else { 36 };
                let partition_panel = RECT {
                    left: panel_left + 16,
                    top: partition_top,
                    right: panel_right - 16,
                    bottom: partition_top + partition_height,
                };
                if selected_number.is_some() {
                    let actions_y = partition_top + 54;
                    let mut x = partition_panel.left + 12;
                    let mut add_partition_button =
                        |width: i32, action: Action, enabled: bool, kind: ButtonKind| {
                            buttons.push(ButtonHit {
                                rect: RECT {
                                    left: x,
                                    top: actions_y,
                                    right: x + width,
                                    bottom: actions_y + 26,
                                },
                                action,
                                enabled,
                                kind,
                            });
                            x += width + 6;
                        };
                    let extended = selected_number
                        .and_then(|number| disk.partition(number))
                        .is_some_and(|part| part.is_extended);
                    let can_partition = has_ref && !extended;
                    add_partition_button(64, Action::Clone, can_partition, ButtonKind::Normal);
                    add_partition_button(72, Action::Backup, can_partition, ButtonKind::Normal);
                    add_partition_button(56, Action::Edit, can_partition, ButtonKind::Normal);
                    add_partition_button(108, Action::Resize, can_partition, ButtonKind::Normal);
                    add_partition_button(60, Action::Move, can_partition, ButtonKind::Normal);
                    add_partition_button(56, Action::Letter, can_partition, ButtonKind::Normal);
                    add_partition_button(62, Action::Label, can_partition, ButtonKind::Normal);
                    add_partition_button(86, Action::FormatFs, can_partition, ButtonKind::Danger);
                    add_partition_button(76, Action::Delete, has_ref, ButtonKind::Danger);
                }

                disks_geom.push(DiskGeom {
                    disk_index: disk.index,
                    panel,
                    bar,
                    partition_panel,
                    selected: selected_number,
                    bars,
                });
                y = panel_bottom + 16;
            }
        }

        let queue_top = y;
        let queue_left = 24;
        let queue_right = width - 24;
        let mut entry_heights = Vec::with_capacity(self.queue.operations.len());
        for entry in &self.queue.operations {
            let mut entry_height = 22;
            if ops::entry_detail(entry).is_some() {
                entry_height += 18;
            }
            entry_heights.push(entry_height);
        }
        let entries_total: i32 = entry_heights.iter().sum();
        let entries_height = if self.queue.operations.is_empty() {
            22
        } else {
            entries_total
        };
        let entries_y = queue_top + 46;
        let hint_y = entries_y + entries_height + 4;
        let queue_bottom = hint_y + 18 + 12;
        let queue_panel = RECT {
            left: queue_left,
            top: queue_top,
            right: queue_right,
            bottom: queue_bottom,
        };

        let apply_width = 154;
        let cancel_width = 96;
        let discard_width = 138;
        let button_y = queue_top + 10;
        let apply_right = queue_right - 14;
        let apply_left = apply_right - apply_width;
        let cancel_left = apply_left - gap - cancel_width;
        let discard_left = cancel_left - gap - discard_width;
        let pending = self.queue.pending_count();
        buttons.push(ButtonHit {
            rect: RECT {
                left: discard_left,
                top: button_y,
                right: discard_left + discard_width,
                bottom: button_y + 28,
            },
            action: Action::DiscardQueue,
            enabled: !self.busy && !self.queue.operations.is_empty(),
            kind: ButtonKind::Normal,
        });
        buttons.push(ButtonHit {
            rect: RECT {
                left: cancel_left,
                top: button_y,
                right: cancel_left + cancel_width,
                bottom: button_y + 28,
            },
            action: Action::CancelApply,
            enabled: self.busy,
            kind: ButtonKind::Normal,
        });
        buttons.push(ButtonHit {
            rect: RECT {
                left: apply_left,
                top: button_y,
                right: apply_right,
                bottom: button_y + 28,
            },
            action: Action::ApplyQueue,
            enabled: !self.busy && pending > 0,
            kind: ButtonKind::Primary,
        });
        let mut entry_y = entries_y;
        for (entry, entry_height) in self.queue.operations.iter().zip(entry_heights.iter()) {
            buttons.push(ButtonHit {
                rect: RECT {
                    left: queue_right - 14 - 62,
                    top: entry_y,
                    right: queue_right - 14,
                    bottom: entry_y + 20,
                },
                action: Action::RemoveQueue(entry.id),
                enabled: !self.busy,
                kind: ButtonKind::Normal,
            });
            entry_y += *entry_height;
        }

        let content_height = (queue_bottom - viewport.top + self.scroll).max(0);
        LayoutState {
            viewport,
            content_height,
            status_rect,
            disks: disks_geom,
            queue_panel,
            queue_entries_y: entries_y,
            queue_entry_heights: entry_heights,
            buttons,
            segments,
        }
    }

    pub fn button_label(&self, action: Action) -> String {
        let s = self.s();
        match action {
            Action::Refresh => s.refresh.to_string(),
            Action::Reboot => s.reboot.to_string(),
            Action::Diagnostics => s.diagnostics.to_string(),
            Action::RestoreBackup => s.restore_backup.to_string(),
            Action::Create(_) => s.create_partition.to_string(),
            Action::FormatDisk { scheme, .. } => match scheme {
                Scheme::Gpt => s.format_gpt.to_string(),
                _ => s.format_mbr.to_string(),
            },
            Action::Convert { target, .. } => match target {
                Scheme::Gpt => s.convert_to_gpt.to_string(),
                _ => s.convert_to_mbr.to_string(),
            },
            Action::RepairBoot(_) => s.repair_boot.to_string(),
            Action::CloneDisk(_) => s.clone_disk.to_string(),
            Action::BackupDisk(_) => s.backup_disk.to_string(),
            Action::Resize => s.resize.to_string(),
            Action::Move => s.move_action.to_string(),
            Action::Clone => s.clone.to_string(),
            Action::Backup => s.backup.to_string(),
            Action::Edit => s.edit.to_string(),
            Action::FormatFs => s.format.to_string(),
            Action::Label => s.label.to_string(),
            Action::Letter => s.letter.to_string(),
            Action::Delete => s.delete.to_string(),
            Action::ApplyQueue => s.apply_changes.to_string(),
            Action::CancelApply => s.cancel.to_string(),
            Action::DiscardQueue => s.discard_queue.to_string(),
            Action::RemoveQueue(_) => s.remove.to_string(),
        }
    }

    pub fn status_line(&self) -> String {
        let s = self.s();
        if let Some(error) = &self.error {
            return error.clone();
        }
        if let Some(drag) = &self.drag {
            let offset = drag.origin_offset as i128 + drag.delta_bytes as i128;
            let mut text = sfmt(
                s.drag_status,
                &[
                    drag.partition_number.to_string(),
                    format_signed(drag.delta_bytes),
                    format_size(offset.clamp(0, i64::MAX as i128) as u64),
                ],
            );
            if drag.delta_bytes == 0 {
                text.push_str(" · ");
                text.push_str(s.drag_hint);
            }
            return text;
        }
        if let Some(notice) = &self.notice {
            return notice.clone();
        }
        if self.busy {
            if self.status.is_empty() {
                return s.applying.to_string();
            }
            return self.status.clone();
        }
        if !self.status.is_empty() {
            return self.status.clone();
        }
        if self.disks.is_empty() {
            return s.no_disks.to_string();
        }
        s.ready.to_string()
    }

    pub fn paint(&self, screen: HDC) {
        let Some(fonts) = &self.fonts else {
            return;
        };
        let width = self.client_width.max(1);
        let height = self.client_height.max(1);
        let client = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let (mem, old_bitmap) = draw::make_buffer(screen, width, height);
        if mem.is_null() {
            return;
        }
        draw::fill_rect(mem, &client, draw::BG);

        let s = self.s();
        let heading_right = (width - 548).max(320);
        let title_rect = RECT {
            left: 24,
            top: 8,
            right: heading_right,
            bottom: 42,
        };
        draw::draw_text_line(
            mem,
            fonts.title,
            &title_rect,
            "PartWin",
            draw::TEXT,
            text_left_color(&title_rect),
        );
        let subtitle_rect = RECT {
            left: 24,
            top: 41,
            right: heading_right,
            bottom: 60,
        };
        let subtitle = format!("{} · v{}", s.subtitle, env!("CARGO_PKG_VERSION"));
        draw::draw_text_line(
            mem,
            fonts.small,
            &subtitle_rect,
            &subtitle,
            draw::MUTED,
            text_left_color(&subtitle_rect),
        );

        self.paint_buttons(mem, fonts, true);

        let status_text = self.status_line();
        let (status_bg, status_border, status_text_color) = if self.error.is_some() {
            (draw::ERROR_BG, draw::ERROR_BORDER, draw::ERROR_TEXT)
        } else if self.notice.is_some() {
            (draw::NOTICE_BG, draw::NOTICE_BORDER, draw::NOTICE_TEXT)
        } else if self.busy || self.drag.is_some() {
            (draw::INFO_BG, draw::INFO_BORDER, draw::INFO_TEXT)
        } else {
            (draw::PANEL, draw::PANEL_BORDER, draw::MUTED)
        };
        draw::round_rect(mem, &self.layout.status_rect, 10, status_bg, status_border);
        let mut status_inner = RECT {
            left: self.layout.status_rect.left + 12,
            top: self.layout.status_rect.top + 2,
            right: self.layout.status_rect.right - 12,
            bottom: self.layout.status_rect.bottom - 2,
        };
        if self.busy
            && let Some(progress) = &self.progress
            && progress.total_bytes > 0
        {
            let bar_rect = RECT {
                left: self.layout.status_rect.right - 242,
                top: self.layout.status_rect.top + 11,
                right: self.layout.status_rect.right - 12,
                bottom: self.layout.status_rect.top + 23,
            };
            status_inner.right = bar_rect.left - 10;
            draw::round_rect(mem, &bar_rect, 6, draw::FIELD_BG, draw::PANEL_BORDER);
            let ratio = (progress.completed_bytes.min(progress.total_bytes) as f64
                / progress.total_bytes as f64)
                .clamp(0.0, 1.0);
            let fill_width = ((bar_rect.right - bar_rect.left - 2) as f64 * ratio).round() as i32;
            if fill_width > 0 {
                let fill_rect = RECT {
                    left: bar_rect.left + 1,
                    top: bar_rect.top + 1,
                    right: bar_rect.left + 1 + fill_width,
                    bottom: bar_rect.bottom - 1,
                };
                draw::round_rect(mem, &fill_rect, 5, draw::PRIMARY_BG, draw::PRIMARY_BORDER);
            }
        }
        draw::draw_text_line(
            mem,
            fonts.body,
            &status_inner,
            &status_text,
            status_text_color,
            text_left_color(&status_inner),
        );

        let viewport = self.layout.viewport;
        let saved = unsafe { SaveDC(mem) };
        unsafe {
            IntersectClipRect(
                mem,
                viewport.left,
                viewport.top,
                viewport.right,
                viewport.bottom,
            );
        }

        if self.disks.is_empty() {
            let empty_rect = RECT {
                left: 24,
                top: viewport.top - self.scroll + 6,
                right: width - 24,
                bottom: viewport.top - self.scroll + 32,
            };
            draw::draw_text_line(
                mem,
                fonts.body,
                &empty_rect,
                s.no_disks,
                draw::MUTED,
                text_left_color(&empty_rect),
            );
        }

        for geom in &self.layout.disks {
            let Some(disk) = self.disks.iter().find(|disk| disk.index == geom.disk_index) else {
                continue;
            };
            draw::round_rect(mem, &geom.panel, 16, draw::PANEL, draw::PANEL_BORDER);
            let title_rect = RECT {
                left: geom.panel.left + 16,
                top: geom.panel.top + 12,
                right: geom.panel.right - 16,
                bottom: geom.panel.top + 36,
            };
            let mut title = disk.name(self.lang);
            title.push_str("  ");
            title.push_str(&disk.path);
            draw::draw_text_line(
                mem,
                fonts.heading,
                &title_rect,
                &title,
                draw::TEXT,
                text_left_color(&title_rect),
            );

            let count_text = if disk.partitions.len() == 1 {
                sfmt(s.partition_count_one, &[disk.partitions.len().to_string()])
            } else {
                sfmt(s.partition_count_many, &[disk.partitions.len().to_string()])
            };
            let count_rect = RECT {
                left: geom.panel.right - 16 - 220,
                top: geom.panel.top + 12,
                right: geom.panel.right - 16,
                bottom: geom.panel.top + 34,
            };
            draw::draw_text_line(
                mem,
                fonts.small,
                &count_rect,
                &count_text,
                draw::MUTED,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );

            let mut meta = format!(
                "{} · {} B/sector · {}",
                format_size(disk.size_bytes),
                disk.sector_size,
                disk.scheme.label(self.lang)
            );
            if let Some(guid) = &disk.disk_guid {
                meta.push_str(" · ");
                meta.push_str(guid);
            } else if let Some(signature) = disk.disk_signature {
                meta.push_str(&format!(" · MBR 0x{signature:08X}"));
            }
            let meta_rect = RECT {
                left: geom.panel.left + 16,
                top: geom.panel.top + 35,
                right: geom.panel.right - 16,
                bottom: geom.panel.top + 53,
            };
            draw::draw_text_line(
                mem,
                fonts.small,
                &meta_rect,
                &meta,
                draw::MUTED,
                text_left_color(&meta_rect),
            );

            draw::round_rect(mem, &geom.bar, 10, draw::FREE_BG, draw::PANEL_BORDER);
            for bar in &geom.bars {
                match &bar.kind {
                    BarVisualKind::Free {
                        offset_bytes,
                        size_bytes,
                    } => {
                        draw::fill_rect(mem, &bar.rect, draw::FREE_BG);
                        draw::frame_rect(mem, &bar.rect, draw::FREE_BORDER);
                        let bar_width = bar.rect.right - bar.rect.left;
                        let is_nested = bar.rect.top > geom.bar.top + 4;
                        if !is_nested && bar_width > 74 {
                            let caption =
                                format!("{} · {}", s.free_space, format_size(*size_bytes));
                            let caption_rect = RECT {
                                left: bar.rect.left + 7,
                                top: bar.rect.top,
                                right: bar.rect.right - 4,
                                bottom: bar.rect.bottom,
                            };
                            let _ = offset_bytes;
                            draw::draw_text_line(
                                mem,
                                fonts.small,
                                &caption_rect,
                                &caption,
                                draw::FAINT,
                                text_left_color(&caption_rect),
                            );
                        }
                    }
                    BarVisualKind::Partition { number } => {
                        let Some(part) = disk.partition(*number) else {
                            continue;
                        };
                        let (fill, border) = role_colors(part);
                        draw::round_rect(mem, &bar.rect, 8, fill, border);
                        let selected = geom.selected == Some(*number);
                        let dragging = self.drag.as_ref().is_some_and(|drag| {
                            drag.disk_index == disk.index && drag.partition_number == *number
                        });
                        if selected || dragging {
                            let outline = RECT {
                                left: bar.rect.left,
                                top: bar.rect.top,
                                right: bar.rect.right,
                                bottom: bar.rect.bottom,
                            };
                            draw::round_rect(mem, &outline, 8, fill, draw::TEXT);
                            let inner = RECT {
                                left: bar.rect.left + 1,
                                top: bar.rect.top + 1,
                                right: bar.rect.right - 1,
                                bottom: bar.rect.bottom - 1,
                            };
                            draw::round_rect(mem, &inner, 7, fill, draw::TEXT);
                        }
                        let bar_width = bar.rect.right - bar.rect.left;
                        let bar_height = bar.rect.bottom - bar.rect.top;
                        let label = part.label(self.lang);
                        if bar.is_logical || bar_height < 38 {
                            if bar_width >= 22 {
                                let text = if bar_width >= 48 {
                                    label
                                } else {
                                    format!("#{number}")
                                };
                                let text_rect = RECT {
                                    left: bar.rect.left + 4,
                                    top: bar.rect.top,
                                    right: bar.rect.right - 4,
                                    bottom: bar.rect.bottom,
                                };
                                draw::draw_text_line(
                                    mem,
                                    fonts.small,
                                    &text_rect,
                                    &text,
                                    draw::TEXT,
                                    text_left_color(&text_rect),
                                );
                            }
                        } else if bar_width >= 22 {
                            let index_rect = RECT {
                                left: bar.rect.left + 6,
                                top: bar.rect.top + 4,
                                right: bar.rect.right - 4,
                                bottom: bar.rect.top + 18,
                            };
                            draw::draw_text_line(
                                mem,
                                fonts.small,
                                &index_rect,
                                &format!("#{number}"),
                                draw::TEXT,
                                text_left_color(&index_rect),
                            );
                            if bar_width >= 46 {
                                let name_rect = RECT {
                                    left: bar.rect.left + 6,
                                    top: bar.rect.top + 18,
                                    right: bar.rect.right - 4,
                                    bottom: bar.rect.top + 38,
                                };
                                draw::draw_text_line(
                                    mem,
                                    fonts.bold,
                                    &name_rect,
                                    &label,
                                    draw::TEXT,
                                    text_left_color(&name_rect),
                                );
                            }
                            if bar_width >= 118 {
                                let size_rect = RECT {
                                    left: bar.rect.left + 6,
                                    top: bar.rect.top + 38,
                                    right: bar.rect.right - 4,
                                    bottom: bar.rect.bottom - 4,
                                };
                                draw::draw_text_line(
                                    mem,
                                    fonts.small,
                                    &size_rect,
                                    &format_size(part.size_bytes),
                                    draw::TEXT,
                                    text_left_color(&size_rect),
                                );
                            }
                        }
                    }
                }
            }

            let hint_rect = RECT {
                left: geom.panel.left + 16,
                top: geom.bar.bottom + 6,
                right: geom.panel.right - 16,
                bottom: geom.bar.bottom + 24,
            };
            draw::draw_text_line(
                mem,
                fonts.small,
                &hint_rect,
                s.bar_hint,
                draw::MUTED,
                text_left_color(&hint_rect),
            );

            draw::round_rect(
                mem,
                &geom.partition_panel,
                10,
                draw::FIELD_BG,
                draw::PANEL_BORDER,
            );
            if let Some(number) = geom.selected
                && let Some(part) = disk.partition(number)
            {
                let title = format!(
                    "{} · {}",
                    sfmt(s.partition, &[number.to_string()]),
                    part.label(self.lang)
                );
                let title_rect = RECT {
                    left: geom.partition_panel.left + 12,
                    top: geom.partition_panel.top + 7,
                    right: geom.partition_panel.right - 12,
                    bottom: geom.partition_panel.top + 27,
                };
                draw::draw_text_line(
                    mem,
                    fonts.bold,
                    &title_rect,
                    &title,
                    draw::TEXT,
                    text_left_color(&title_rect),
                );
                let mut meta = format!(
                    "{}: {} ({}) · {}: {} · {}: {} · {}: {}",
                    s.type_label,
                    part.type_name.as_deref().unwrap_or(&part.type_id),
                    part.type_id,
                    s.start_label,
                    format_size(part.offset_bytes),
                    s.size_label,
                    format_size(part.size_bytes),
                    s.end_label,
                    format_size(part.offset_bytes.saturating_add(part.size_bytes)),
                );
                if part.active == Some(true) {
                    meta.push_str(" · ");
                    meta.push_str(s.active_label);
                }
                if part.hidden {
                    meta.push_str(" · ");
                    meta.push_str(s.hidden_label);
                }
                if part.is_boot() && part.active != Some(true) {
                    meta.push_str(" · ");
                    meta.push_str(s.boot_label);
                }
                let meta_rect = RECT {
                    left: geom.partition_panel.left + 12,
                    top: geom.partition_panel.top + 28,
                    right: geom.partition_panel.right - 12,
                    bottom: geom.partition_panel.top + 46,
                };
                draw::draw_text_line(
                    mem,
                    fonts.small,
                    &meta_rect,
                    &meta,
                    draw::MUTED,
                    text_left_color(&meta_rect),
                );
            } else {
                let prompt_rect = RECT {
                    left: geom.partition_panel.left + 12,
                    top: geom.partition_panel.top,
                    right: geom.partition_panel.right - 12,
                    bottom: geom.partition_panel.bottom,
                };
                draw::draw_text_line(
                    mem,
                    fonts.small,
                    &prompt_rect,
                    s.select_prompt,
                    draw::MUTED,
                    text_left_color(&prompt_rect),
                );
            }
        }

        // Queue panel
        draw::round_rect(
            mem,
            &self.layout.queue_panel,
            14,
            draw::PANEL,
            draw::PANEL_BORDER,
        );
        let queue_title_rect = RECT {
            left: self.layout.queue_panel.left + 14,
            top: self.layout.queue_panel.top + 10,
            right: self.layout.queue_panel.right - 420,
            bottom: self.layout.queue_panel.top + 34,
        };
        let queue_title = sfmt(s.queue_title, &[self.queue.operations.len().to_string()]);
        draw::draw_text_line(
            mem,
            fonts.heading,
            &queue_title_rect,
            &queue_title,
            draw::TEXT,
            text_left_color(&queue_title_rect),
        );
        let mut entry_y = self.layout.queue_entries_y;
        if self.queue.operations.is_empty() {
            let empty_rect = RECT {
                left: self.layout.queue_panel.left + 14,
                top: entry_y,
                right: self.layout.queue_panel.right - 86,
                bottom: entry_y + 20,
            };
            draw::draw_text_line(
                mem,
                fonts.small,
                &empty_rect,
                s.queue_empty,
                draw::MUTED,
                text_left_color(&empty_rect),
            );
        }
        for (index, entry) in self.queue.operations.iter().enumerate() {
            let height = self
                .layout
                .queue_entry_heights
                .get(index)
                .copied()
                .unwrap_or(22);
            let label = ops::operation_label(&entry.operation, self.lang);
            let state = ops::state_label(entry.state, self.lang);
            let line = format!("#{} [{}] {}", entry.id, state, label);
            let color = match entry.state {
                OfflineState::Pending => draw::TEXT,
                OfflineState::Running => draw::INFO_TEXT,
                OfflineState::Done => draw::MUTED,
                OfflineState::Failed => draw::ERROR_TEXT,
            };
            let line_rect = RECT {
                left: self.layout.queue_panel.left + 14,
                top: entry_y,
                right: self.layout.queue_panel.right - 86,
                bottom: entry_y + 20,
            };
            draw::draw_text_line(
                mem,
                fonts.body,
                &line_rect,
                &line,
                color,
                text_left_color(&line_rect),
            );
            if let Some(detail) = ops::entry_detail(entry) {
                let detail_color = if entry.state == OfflineState::Failed {
                    draw::ERROR_TEXT
                } else {
                    draw::MUTED
                };
                let detail_rect = RECT {
                    left: self.layout.queue_panel.left + 26,
                    top: entry_y + 20,
                    right: self.layout.queue_panel.right - 86,
                    bottom: entry_y + 36,
                };
                draw::draw_text_line(
                    mem,
                    fonts.small,
                    &detail_rect,
                    &detail,
                    detail_color,
                    text_left_color(&detail_rect),
                );
            }
            entry_y += height;
        }
        let hint_rect = RECT {
            left: self.layout.queue_panel.left + 14,
            top: self.layout.queue_panel.bottom - 30,
            right: self.layout.queue_panel.right - 14,
            bottom: self.layout.queue_panel.bottom - 12,
        };
        draw::draw_text_line(
            mem,
            fonts.small,
            &hint_rect,
            s.queue_hint,
            draw::MUTED,
            text_left_color(&hint_rect),
        );

        self.paint_buttons(mem, fonts, false);

        if saved != 0 {
            unsafe {
                RestoreDC(mem, saved);
            }
        }
        unsafe {
            BitBlt(screen, 0, 0, width, height, mem, 0, 0, SRCCOPY);
        }
        draw::free_buffer(mem, old_bitmap);
    }

    fn paint_buttons(&self, hdc: HDC, fonts: &Fonts, header: bool) {
        for button in &self.layout.buttons {
            let is_header = is_header_action(button.action);
            if is_header != header {
                continue;
            }
            let label = self.button_label(button.action);
            let hovered = self.hover == Some(button.action) && button.enabled;
            draw::draw_button(
                hdc,
                fonts,
                button.rect,
                &label,
                button.kind,
                button.enabled,
                hovered,
            );
        }
    }
}

fn gui_queue_path() -> PathBuf {
    if let Some(path) = find_agent_queue_path() {
        return path;
    }
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "X:".to_string());
    PathBuf::from(format!(
        "{}\\PartWin\\offline\\queue.json",
        drive.trim_end_matches('\\')
    ))
}

fn role_colors(part: &PartitionView) -> (COLORREF, COLORREF) {
    if part.is_extended {
        return (draw::ROLE_EXTENDED_BG, draw::ROLE_EXTENDED_BORDER);
    }
    let type_id = part.type_id.to_ascii_uppercase();
    if type_id == "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" || type_id == "0XEF" {
        (draw::ROLE_EFI_BG, draw::ROLE_EFI_BORDER)
    } else if type_id == "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" {
        (draw::ROLE_MSR_BG, draw::ROLE_MSR_BORDER)
    } else if type_id == "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" || type_id == "0X27" {
        (draw::ROLE_RECOVERY_BG, draw::ROLE_RECOVERY_BORDER)
    } else if type_id == "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
        || type_id == "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F"
        || type_id == "0X83"
        || type_id == "0X82"
    {
        (draw::ROLE_LINUX_BG, draw::ROLE_LINUX_BORDER)
    } else if part.hidden {
        (draw::ROLE_HIDDEN_BG, draw::ROLE_HIDDEN_BORDER)
    } else if part.is_boot() {
        (draw::ROLE_BOOT_BG, draw::ROLE_BOOT_BORDER)
    } else {
        (draw::ROLE_DATA_BG, draw::ROLE_DATA_BORDER)
    }
}

enum RawBarItem {
    Free { offset_bytes: u64, size_bytes: u64 },
    Partition(PartitionView),
}

fn compute_widths(weights: &[u64], require_min: &[bool], total_px: f64, min_px: f64) -> Vec<f64> {
    let count = weights.len();
    let total_weight: u64 = weights.iter().sum();
    if count == 0 || total_weight == 0 {
        return vec![0.0; count];
    }
    let raw: Vec<f64> = weights
        .iter()
        .map(|weight| (*weight as f64 / total_weight as f64) * total_px)
        .collect();
    let raw_sum: f64 = raw.iter().sum();
    let raw = if raw_sum > 0.0 {
        raw.iter().map(|width| width / raw_sum * total_px).collect()
    } else {
        raw
    };
    let mut widths = raw.clone();
    let mut fixed = vec![false; count];
    for _ in 0..=count {
        let fixed_count = fixed.iter().filter(|fixed| **fixed).count();
        if fixed_count as f64 * min_px > total_px {
            widths = raw.clone();
            break;
        }
        let mut remaining_weight = 0u64;
        for index in 0..count {
            if !fixed[index] {
                remaining_weight += weights[index];
            }
        }
        let available = total_px - fixed_count as f64 * min_px;
        let mut changed = false;
        for index in 0..count {
            if fixed[index] {
                continue;
            }
            let width = if remaining_weight > 0 {
                (weights[index] as f64 / remaining_weight as f64) * available
            } else {
                0.0
            };
            if require_min[index] && width < min_px {
                fixed[index] = true;
                changed = true;
                break;
            }
        }
        if !changed {
            for index in 0..count {
                widths[index] = if fixed[index] {
                    min_px
                } else if remaining_weight > 0 {
                    (weights[index] as f64 / remaining_weight as f64) * available
                } else {
                    0.0
                };
            }
            break;
        }
    }
    widths
}

fn raw_items(partitions: &[PartitionView], range_start: u64, range_end: u64) -> Vec<RawBarItem> {
    let mut sorted: Vec<&PartitionView> = partitions.iter().collect();
    sorted.sort_by_key(|part| part.offset_bytes);
    let mut items = Vec::new();
    let mut cursor = range_start;
    for part in sorted {
        let start = part.offset_bytes.clamp(range_start, range_end);
        let end = part
            .offset_bytes
            .saturating_add(part.size_bytes)
            .clamp(start, range_end);
        if start > cursor {
            items.push(RawBarItem::Free {
                offset_bytes: cursor,
                size_bytes: start - cursor,
            });
        }
        if end > start {
            items.push(RawBarItem::Partition(part.clone()));
        }
        cursor = cursor.max(end);
    }
    if cursor < range_end {
        items.push(RawBarItem::Free {
            offset_bytes: cursor,
            size_bytes: range_end - cursor,
        });
    }
    items
}

fn layout_raw_items(
    items: &[RawBarItem],
    left: i32,
    total_px: f64,
    min_px: f64,
) -> Vec<(i32, i32)> {
    let weights: Vec<u64> = items
        .iter()
        .map(|item| match item {
            RawBarItem::Free { size_bytes, .. } => *size_bytes,
            RawBarItem::Partition(part) => part.size_bytes,
        })
        .collect();
    let require_min: Vec<bool> = items
        .iter()
        .map(|item| matches!(item, RawBarItem::Partition(_)))
        .collect();
    let widths = compute_widths(&weights, &require_min, total_px, min_px);
    let mut offset = 0.0f64;
    let mut rects = Vec::with_capacity(items.len());
    for width in widths {
        let x1 = left + offset.round() as i32;
        offset += width;
        let x2 = left + offset.round() as i32;
        rects.push((x1, x2.max(x1 + 1)));
    }
    rects
}

fn build_bar_visuals(
    disk: &DiskView,
    displayed: &[PartitionView],
    bar: RECT,
    busy: bool,
    segments: &mut Vec<SegmentHit>,
) -> Vec<BarVisual> {
    let bar_width = (bar.right - bar.left).max(1) as f64;
    let top_level: Vec<PartitionView> = displayed
        .iter()
        .filter(|part| !part.is_logical)
        .cloned()
        .collect();
    let items = raw_items(&top_level, 0, disk.size_bytes);
    let rects = layout_raw_items(&items, bar.left, bar_width, 26.0);
    let mut visuals = Vec::new();
    for (item, (x1, x2)) in items.iter().zip(rects.iter()) {
        let rect = RECT {
            left: *x1,
            top: bar.top + 4,
            right: *x2,
            bottom: bar.bottom - 4,
        };
        match item {
            RawBarItem::Free {
                offset_bytes,
                size_bytes,
            } => {
                if rect.right - rect.left > 0 {
                    visuals.push(BarVisual {
                        rect,
                        kind: BarVisualKind::Free {
                            offset_bytes: *offset_bytes,
                            size_bytes: *size_bytes,
                        },
                        is_logical: false,
                    });
                }
            }
            RawBarItem::Partition(part) => {
                visuals.push(BarVisual {
                    rect,
                    kind: BarVisualKind::Partition {
                        number: part.number,
                    },
                    is_logical: false,
                });
                segments.push(SegmentHit {
                    rect,
                    disk_index: disk.index,
                    partition_number: part.number,
                    draggable: !busy && !part.is_extended && disk.reference.is_some(),
                    track_rect: bar,
                });
                if part.is_extended {
                    let container_start = part.offset_bytes;
                    let container_end = part.offset_bytes.saturating_add(part.size_bytes);
                    let logicals: Vec<PartitionView> = displayed
                        .iter()
                        .filter(|logical| {
                            logical.is_logical
                                && logical.offset_bytes >= container_start
                                && logical.offset_bytes.saturating_add(logical.size_bytes)
                                    <= container_end
                        })
                        .cloned()
                        .collect();
                    if !logicals.is_empty() {
                        let nested_items = raw_items(&logicals, container_start, container_end);
                        let container_width = (rect.right - rect.left).max(1) as f64;
                        let nested_min = (24.0_f64).min((container_width * 0.35).max(4.0));
                        let nested_rects =
                            layout_raw_items(&nested_items, rect.left, container_width, nested_min);
                        for (nested_item, (nx1, nx2)) in
                            nested_items.iter().zip(nested_rects.iter())
                        {
                            match nested_item {
                                RawBarItem::Free {
                                    offset_bytes,
                                    size_bytes,
                                } => {
                                    let nested_rect = RECT {
                                        left: *nx1,
                                        top: bar.top + 4,
                                        right: *nx2,
                                        bottom: bar.bottom - 4,
                                    };
                                    if nested_rect.right > nested_rect.left {
                                        visuals.push(BarVisual {
                                            rect: nested_rect,
                                            kind: BarVisualKind::Free {
                                                offset_bytes: *offset_bytes,
                                                size_bytes: *size_bytes,
                                            },
                                            is_logical: false,
                                        });
                                    }
                                }
                                RawBarItem::Partition(logical) => {
                                    let nested_rect = RECT {
                                        left: *nx1,
                                        top: bar.top + 22,
                                        right: *nx2,
                                        bottom: bar.bottom - 22,
                                    };
                                    visuals.push(BarVisual {
                                        rect: nested_rect,
                                        kind: BarVisualKind::Partition {
                                            number: logical.number,
                                        },
                                        is_logical: true,
                                    });
                                    segments.push(SegmentHit {
                                        rect: nested_rect,
                                        disk_index: disk.index,
                                        partition_number: logical.number,
                                        draggable: !busy && disk.reference.is_some(),
                                        track_rect: bar,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    visuals
}

// Re-exported for callers that only import ui.
pub fn rect_contains(rect: &RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}
