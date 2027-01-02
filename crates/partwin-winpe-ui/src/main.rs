#![windows_subsystem = "windows"]

mod dialogs;
mod draw;
mod i18n;
mod ops;
mod ui;

use std::ffi::c_void;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use partwin_core::offline::{
    OfflineOperation, OfflineProgress, OfflineState, execute_offline_operation,
};
use partwin_core::partition::gpt;
use partwin_core::plan::{CancelToken, PlanOperation, PlanProgress};
use partwin_core::{BackupKind, CreatePartitionOptions, PartitionMetadataUpdate, inspect_backup};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT, UpdateWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetMessageW, GetScrollInfo, GetWindowLongPtrW, IDC_ARROW, KillTimer,
    LoadCursorW, MINMAXINFO, MSG, PostQuitMessage, RegisterClassExW, SB_BOTTOM, SB_ENDSCROLL,
    SB_LINEDOWN, SB_LINEUP, SB_PAGEDOWN, SB_PAGEUP, SB_THUMBPOSITION, SB_THUMBTRACK, SB_TOP,
    SB_VERT, SCROLLINFO, SIF_TRACKPOS, SW_SHOW, SetTimer, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, WM_CAPTURECHANGED, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND,
    WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCCREATE, WM_PAINT, WM_SIZE, WM_TIMER, WM_VSCROLL, WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    WS_VSCROLL,
};

use crate::dialogs::{
    ComboOption, DialogSpec, FieldKind, FieldSpec, Validator, confirm, error_box, input_dialog,
};
use crate::i18n::{Lang, Strings, sfmt};
use crate::ops::{DiskView, PartitionView, Scheme, format_size};
use crate::ui::{
    Action, AppState, DragState, TIMER_WORKER, WorkerState, is_header_action, rect_contains,
};

const MAIN_CLASS: &str = "PartWinWinPeUi";
const WM_APP: u32 = 0x8000;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

fn append_log(path: &Path, message: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{message}");
        let _ = file.flush();
    }
}

fn bool_value(value: &str) -> bool {
    value == "true"
}

fn yes_no(options: (&str, &str)) -> Vec<ComboOption> {
    vec![
        ComboOption {
            label: options.0.to_string(),
            value: "true".to_string(),
        },
        ComboOption {
            label: options.1.to_string(),
            value: "false".to_string(),
        },
    ]
}

fn alignment_options(s: &Strings) -> Vec<ComboOption> {
    vec![
        ComboOption {
            label: s.alignment_1m.to_string(),
            value: ops::MIB.to_string(),
        },
        ComboOption {
            label: "4 KiB".to_string(),
            value: "4096".to_string(),
        },
        ComboOption {
            label: "512 B".to_string(),
            value: "512".to_string(),
        },
    ]
}

fn gpt_options(lang: Lang) -> Vec<ComboOption> {
    ops::gpt_types(lang)
        .into_iter()
        .map(|(value, label)| ComboOption { label, value })
        .collect()
}

fn disk_options(disks: &[DiskView], lang: Lang, exclude: Option<u32>) -> Vec<ComboOption> {
    disks
        .iter()
        .filter(|disk| exclude != Some(disk.index))
        .map(|disk| ComboOption {
            label: format!(
                "{} · {} · {}",
                disk.name(lang),
                format_size(disk.size_bytes),
                disk.scheme.label(lang)
            ),
            value: disk.index.to_string(),
        })
        .collect()
}

fn require_disk_ref(
    hwnd: HWND,
    disk: &DiskView,
    s: &Strings,
) -> Option<partwin_core::offline::OfflineDiskRef> {
    if let Some(reference) = disk.reference.clone() {
        return Some(reference);
    }
    let message = s.no_disk_ref.to_string();
    let title = s.error_title.to_string();
    error_box(hwnd, &message, &title);
    None
}

struct PlanGroup {
    disk_index: u32,
    operations: Vec<PlanOperation>,
    ids: Vec<u64>,
}

fn offline_to_plan(operation: &OfflineOperation) -> Option<PlanOperation> {
    match operation {
        OfflineOperation::CreatePartition { options, .. } => {
            Some(PlanOperation::Create(options.clone()))
        }
        OfflineOperation::DeletePartition { partition, .. } => Some(PlanOperation::Delete {
            partition_number: *partition,
        }),
        OfflineOperation::MovePartition {
            partition,
            delta_bytes,
            ..
        } => Some(PlanOperation::Move {
            partition_number: *partition,
            delta_bytes: *delta_bytes,
        }),
        OfflineOperation::EditPartition {
            partition, update, ..
        } => Some(PlanOperation::Edit {
            partition_number: *partition,
            update: update.clone(),
        }),
        _ => None,
    }
}

fn write_progress(path: &Path, completed_bytes: u64, total_bytes: u64) {
    let progress = OfflineProgress {
        operation_id: 0,
        completed_bytes,
        total_bytes,
    };
    if let Ok(bytes) = serde_json::to_vec(&progress) {
        let _ = std::fs::write(path, bytes);
    }
}

impl AppState {
    fn persist_queue(&self) -> Result<(), String> {
        if let Some(parent) = self.queue_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        self.queue
            .save_atomic(&self.queue_path)
            .map_err(|err| err.to_string())
    }

    fn refresh_disks(&mut self, show_status: bool) {
        match ops::load_disks() {
            Ok(disks) => {
                self.disks = disks;
                if let Some((disk_index, partition_number)) = self.selected
                    && !self.disks.iter().any(|disk| {
                        disk.index == disk_index && disk.partition(partition_number).is_some()
                    })
                {
                    self.selected = None;
                }
                if show_status {
                    self.status = self.s().status_refreshed.to_string();
                    self.error = None;
                    self.notice = None;
                }
            }
            Err(err) => {
                let message = sfmt(self.s().status_disk_error, &[err]);
                self.error = Some(message);
                if show_status {
                    self.notice = None;
                    self.status.clear();
                }
            }
        }
        self.relayout();
        self.invalidate();
    }

    fn selected_disk_partition(&self) -> Option<(DiskView, PartitionView)> {
        let (disk_index, partition_number) = self.selected?;
        let disk = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)?
            .clone();
        let partition = disk.partition(partition_number)?.clone();
        Some((disk, partition))
    }

    fn open_dialog(&self, spec: DialogSpec) -> Option<Vec<String>> {
        let font = self
            .fonts
            .as_ref()
            .map(|fonts| fonts.body)
            .unwrap_or(null_mut());
        input_dialog(self.hwnd, font, spec)
    }

    fn button_at(&self, x: i32, y: i32) -> Option<Action> {
        let in_viewport = rect_contains(&self.layout.viewport, x, y);
        self.layout.buttons.iter().find_map(|button| {
            if !button.enabled || !rect_contains(&button.rect, x, y) {
                return None;
            }
            let is_header = is_header_action(button.action);
            if !is_header && !in_viewport {
                return None;
            }
            Some(button.action)
        })
    }

    fn segment_at(&self, x: i32, y: i32) -> Option<ui::SegmentHit> {
        self.layout
            .segments
            .iter()
            .rev()
            .find(|segment| rect_contains(&segment.rect, x, y))
            .copied()
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if self.drag.is_some() {
            let mut changed = false;
            if let Some(drag) = self.drag.as_mut() {
                let raw = ((x - drag.start_x) as f64 / drag.track_width as f64)
                    * drag.disk_size_bytes as f64;
                let snapped = ops::snap_delta(raw.round() as i64);
                let next = snapped.clamp(drag.min_delta, drag.max_delta);
                if next != drag.delta_bytes {
                    drag.delta_bytes = next;
                    changed = true;
                }
            }
            if changed {
                self.relayout();
                self.invalidate();
            }
            return;
        }
        let next_hover =
            if rect_contains(&self.layout.viewport, x, y)
                || self.layout.buttons.iter().any(|button| {
                    is_header_action(button.action) && rect_contains(&button.rect, x, y)
                })
            {
                self.button_at(x, y)
            } else {
                None
            };
        if next_hover != self.hover {
            self.hover = next_hover;
            self.invalidate();
        }
    }

    fn on_lbutton_down(&mut self, x: i32, y: i32) {
        if let Some(action) = self.button_at(x, y) {
            self.handle_action(action);
            return;
        }
        if self.busy {
            return;
        }
        if !rect_contains(&self.layout.viewport, x, y) {
            return;
        }
        let Some(segment) = self.segment_at(x, y) else {
            return;
        };
        self.selected = Some((segment.disk_index, segment.partition_number));
        if segment.draggable {
            let Some(disk) = self
                .disks
                .iter()
                .find(|disk| disk.index == segment.disk_index)
                .cloned()
            else {
                return;
            };
            let displayed = self.displayed_partitions(&disk);
            let Some(part) = displayed
                .iter()
                .find(|part| part.number == segment.partition_number)
            else {
                return;
            };
            let offset = part.offset_bytes;
            let (min_delta, max_delta) = ops::move_bounds(&disk, part, offset, &displayed);
            if min_delta <= max_delta && !(min_delta >= 0 && max_delta <= 0) {
                let track_width = (segment.track_rect.right - segment.track_rect.left).max(1);
                self.drag = Some(DragState {
                    disk_index: segment.disk_index,
                    partition_number: segment.partition_number,
                    start_x: x,
                    origin_offset: offset,
                    disk_size_bytes: disk.size_bytes,
                    min_delta,
                    max_delta,
                    track_width,
                    delta_bytes: 0,
                });
                unsafe {
                    SetCapture(self.hwnd);
                }
            }
        }
        self.relayout();
        self.invalidate();
    }

    fn on_lbutton_up(&mut self, _x: i32, _y: i32) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        unsafe {
            ReleaseCapture();
        }
        if drag.delta_bytes != 0 {
            let Some(disk) = self.disks.iter().find(|disk| disk.index == drag.disk_index) else {
                return;
            };
            let Some(reference) = disk.reference.clone() else {
                let message = self.s().no_disk_ref.to_string();
                let title = self.s().error_title.to_string();
                error_box(self.hwnd, &message, &title);
                return;
            };
            self.enqueue_operation(OfflineOperation::MovePartition {
                disk: reference,
                partition: drag.partition_number,
                delta_bytes: drag.delta_bytes,
            });
        }
        self.relayout();
        self.invalidate();
    }

    fn on_capture_lost(&mut self) {
        if self.drag.take().is_some() {
            self.relayout();
            self.invalidate();
        }
    }

    fn on_wheel(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        let step = if delta > 0 { -72 } else { 72 };
        let scroll = (self.scroll + step).clamp(0, self.max_scroll);
        if scroll != self.scroll {
            self.scroll = scroll;
            self.relayout();
            self.invalidate();
        }
    }

    fn on_vscroll(&mut self, wparam: WPARAM) {
        let request = (wparam & 0xFFFF) as i32;
        let page = (self.layout.viewport.bottom - self.layout.viewport.top).max(1);
        let mut next = self.scroll;
        match request {
            SB_LINEUP => next -= 44,
            SB_LINEDOWN => next += 44,
            SB_PAGEUP => next -= page,
            SB_PAGEDOWN => next += page,
            SB_THUMBTRACK | SB_THUMBPOSITION => {
                let mut info = SCROLLINFO {
                    cbSize: std::mem::size_of::<SCROLLINFO>() as u32,
                    fMask: SIF_TRACKPOS,
                    nMin: 0,
                    nMax: 0,
                    nPage: 0,
                    nPos: 0,
                    nTrackPos: 0,
                };
                if unsafe { GetScrollInfo(self.hwnd, SB_VERT, &mut info) } != 0 {
                    next = info.nTrackPos;
                }
            }
            SB_TOP => next = 0,
            SB_BOTTOM => next = self.max_scroll,
            SB_ENDSCROLL => {}
            _ => {}
        }
        let clamped = next.clamp(0, self.max_scroll);
        if clamped != self.scroll {
            self.scroll = clamped;
            self.relayout();
            self.invalidate();
        }
    }

    fn on_keydown(&mut self, key: u32) {
        if key == 0x1B && self.drag.take().is_some() {
            unsafe {
                ReleaseCapture();
            }
            self.relayout();
            self.invalidate();
        } else if key == 0x74 && !self.busy {
            self.refresh_disks(true);
        }
    }

    fn on_close(&mut self) {
        if self.busy {
            let message = self.s().busy_close.to_string();
            let title = self.s().confirm_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        }
        if self.queue.pending_count() > 0 {
            let message = self.s().confirm_close.to_string();
            let title = self.s().confirm_title.to_string();
            if !confirm(self.hwnd, &message, &title, true) {
                return;
            }
        }
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }

    fn enqueue_operation(&mut self, operation: OfflineOperation) {
        self.queue.enqueue(operation);
        self.notice = Some(self.s().status_queued.to_string());
        self.error = None;
        self.status.clear();
        if let Err(err) = self.persist_queue() {
            let message = sfmt(self.s().status_queue_error, &[err]);
            self.error = Some(message);
            self.notice = None;
        }
        self.relayout();
        self.invalidate();
    }

    fn handle_action(&mut self, action: Action) {
        if matches!(action, Action::CancelApply) {
            self.action_cancel_apply();
            return;
        }
        if self.busy {
            return;
        }
        match action {
            Action::Refresh => self.refresh_disks(true),
            Action::Reboot => self.action_reboot(),
            Action::Diagnostics => self.action_diagnostics(),
            Action::RestoreBackup => self.action_restore(),
            Action::Create(disk_index) => self.action_create(disk_index),
            Action::FormatDisk { disk_index, scheme } => {
                self.action_format_disk(disk_index, scheme);
            }
            Action::RepairBoot(disk_index) => self.action_repair_boot(disk_index),
            Action::Convert { disk_index, target } => self.action_convert(disk_index, target),
            Action::CloneDisk(disk_index) => self.action_clone_disk(disk_index),
            Action::BackupDisk(disk_index) => self.action_backup(disk_index, None),
            Action::Resize => self.action_resize(),
            Action::Move => self.action_move(),
            Action::Clone => self.action_clone_partition(),
            Action::Backup => {
                if let Some((disk, partition)) = self.selected_disk_partition() {
                    self.action_backup(disk.index, Some(partition));
                }
            }
            Action::Edit => self.action_edit(),
            Action::FormatFs => self.action_format(),
            Action::Label => self.action_label(),
            Action::Letter => self.action_letter(),
            Action::Delete => self.action_delete(),
            Action::ApplyQueue => self.action_apply(),
            Action::CancelApply => {}
            Action::DiscardQueue => self.action_discard(),
            Action::RemoveQueue(id) => self.action_remove_queue(id),
        }
    }

    fn action_diagnostics(&mut self) {
        let s = self.s();
        let path_error = s.invalid_file.to_string();
        let validate = move |values: &[String]| {
            if values.first().is_none_or(|value| value.trim().is_empty()) {
                return Err(path_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title: s.diagnostics_title.to_string(),
            fields: vec![FieldSpec {
                label: s.backup_file.to_string(),
                kind: FieldKind::FileSave {
                    title: s.diagnostics_title.to_string(),
                    filter: s.filter_json.to_string(),
                    default_extension: "json".to_string(),
                },
                default: String::new(),
            }],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let path = values[0].trim().to_string();
        let report =
            partwin_core::diagnostics::build_diagnostics_report(Some(&self.queue_path), true);
        match partwin_core::diagnostics::write_diagnostics_report(&report, Path::new(&path)) {
            Ok(()) => {
                let message = sfmt(self.s().diagnostics_saved, &[path]);
                self.notice = Some(message);
                self.error = None;
                self.status.clear();
            }
            Err(err) => {
                let message = err.to_string();
                self.error = Some(message);
                self.notice = None;
            }
        }
        self.invalidate();
    }

    fn action_restore(&mut self) {
        let s = self.s();
        if self.disks.is_empty() {
            let message = s.no_disks.to_string();
            let title = s.error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        }
        let disk_options: Vec<ComboOption> = self
            .disks
            .iter()
            .map(|disk| ComboOption {
                label: format!(
                    "{} · {} · {}",
                    disk.name(self.lang),
                    format_size(disk.size_bytes),
                    disk.scheme.label(self.lang)
                ),
                value: disk.index.to_string(),
            })
            .collect();
        let default_disk = disk_options[0].value.clone();
        let file_error = s.invalid_file.to_string();
        let dest_error = s.no_destination.to_string();
        let part_error = s.invalid_dest_partition.to_string();
        let validate = move |values: &[String]| {
            if values.first().is_none_or(|value| value.trim().is_empty()) {
                return Err(file_error.clone());
            }
            if values.get(1).is_none_or(|value| value.trim().is_empty()) {
                return Err(dest_error.clone());
            }
            let partition_text = values.get(2).map(String::as_str).unwrap_or("").trim();
            if !partition_text.is_empty()
                && (!partition_text.chars().all(|ch| ch.is_ascii_digit())
                    || partition_text.parse::<u32>().ok().is_none_or(|n| n == 0))
            {
                return Err(part_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title: s.restore_title.to_string(),
            fields: vec![
                FieldSpec {
                    label: s.restore_file.to_string(),
                    kind: FieldKind::FileOpen {
                        title: s.restore_title.to_string(),
                        filter: s.filter_backups.to_string(),
                    },
                    default: String::new(),
                },
                FieldSpec {
                    label: s.destination_disk.to_string(),
                    kind: FieldKind::Combo(disk_options.clone()),
                    default: default_disk,
                },
                FieldSpec {
                    label: s.dest_partition_optional.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let file = values[0].trim().to_string();
        let info = match inspect_backup(Path::new(&file)) {
            Ok(info) => info,
            Err(err) => {
                let message = err.to_string();
                let title = s.error_title.to_string();
                error_box(self.hwnd, &message, &title);
                return;
            }
        };
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index.to_string() == values[1])
            .cloned()
        else {
            let message = s.no_destination.to_string();
            let title = s.error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = s.no_disk_ref.to_string();
            let title = s.error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let dest_partition = if info.kind == BackupKind::Disk {
            None
        } else {
            let text = values[2].trim();
            if text.is_empty() {
                None
            } else {
                text.parse::<u32>().ok().filter(|number| *number > 0)
            }
        };
        let kind_text = if info.kind == BackupKind::Disk {
            s.restore_content_disk.to_string()
        } else {
            sfmt(
                s.restore_content_partition,
                &[info.source_partition.to_string()],
            )
        };
        let dest_text = format!(
            "{} ({})",
            disk.name(self.lang),
            format_size(disk.size_bytes)
        );
        let confirm_text = sfmt(
            s.confirm_restore,
            &[kind_text, format_size(info.payload_bytes), dest_text],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::Restore {
            file,
            dest_disk: reference,
            dest_partition,
        });
    }

    fn action_remove_queue(&mut self, id: u64) {
        if self.queue.remove(id).is_err() {
            return;
        }
        if let Err(err) = self.persist_queue() {
            let message = sfmt(self.s().status_queue_error, &[err]);
            self.error = Some(message);
        }
        self.relayout();
        self.invalidate();
    }

    fn action_cancel_apply(&mut self) {
        let mut requested = false;
        if let Some(token) = &self.cancel_token {
            token.cancel();
            requested = true;
        }
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::SeqCst);
            requested = true;
        }
        if requested {
            self.status = self.s().status_cancelling.to_string();
            self.invalidate();
        }
    }

    fn action_reboot(&mut self) {
        let message = self.s().confirm_reboot.to_string();
        let title = self.s().confirm_title.to_string();
        if !confirm(self.hwnd, &message, &title, true) {
            return;
        }
        let _ = Command::new("wpeutil").arg("reboot").spawn();
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }

    fn action_discard(&mut self) {
        if self.queue.operations.is_empty() {
            return;
        }
        self.queue.clear();
        self.notice = Some(self.s().status_discarded.to_string());
        self.error = None;
        self.status.clear();
        if let Err(err) = self.persist_queue() {
            let message = sfmt(self.s().status_queue_error, &[err]);
            self.error = Some(message);
            self.notice = None;
        }
        self.relayout();
        self.invalidate();
    }

    fn action_create(&mut self, disk_index: u32) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let align_options = alignment_options(s);
        let default_alignment = ops::MIB.to_string();
        let (fields, validate): (Vec<FieldSpec>, Option<Validator>) = if disk.scheme == Scheme::Mbr
        {
            let size_error = s.invalid_size.to_string();
            let type_error = s.invalid_mbr_type.to_string();
            let validate = move |values: &[String]| {
                if ops::parse_mib(values.first().map(String::as_str).unwrap_or("")).is_none() {
                    return Err(size_error.clone());
                }
                if ops::parse_mbr_type(values.get(1).map(String::as_str).unwrap_or("")).is_none() {
                    return Err(type_error.clone());
                }
                Ok(())
            };
            (
                vec![
                    FieldSpec {
                        label: s.size_mib.to_string(),
                        kind: FieldKind::Text,
                        default: "1024".to_string(),
                    },
                    FieldSpec {
                        label: s.mbr_type.to_string(),
                        kind: FieldKind::Text,
                        default: "0x07".to_string(),
                    },
                    FieldSpec {
                        label: s.logical_partition.to_string(),
                        kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                        default: "false".to_string(),
                    },
                    FieldSpec {
                        label: s.alignment.to_string(),
                        kind: FieldKind::Combo(align_options),
                        default: default_alignment,
                    },
                ],
                Some(Box::new(validate) as Validator),
            )
        } else {
            let gpt = gpt_options(self.lang);
            let default_gpt = gpt[0].value.clone();
            let size_error = s.invalid_size.to_string();
            let validate = move |values: &[String]| {
                if ops::parse_mib(values.first().map(String::as_str).unwrap_or("")).is_none() {
                    return Err(size_error.clone());
                }
                Ok(())
            };
            (
                vec![
                    FieldSpec {
                        label: s.size_mib.to_string(),
                        kind: FieldKind::Text,
                        default: "1024".to_string(),
                    },
                    FieldSpec {
                        label: s.name_optional.to_string(),
                        kind: FieldKind::Text,
                        default: String::new(),
                    },
                    FieldSpec {
                        label: s.gpt_type.to_string(),
                        kind: FieldKind::Combo(gpt),
                        default: default_gpt,
                    },
                    FieldSpec {
                        label: s.alignment.to_string(),
                        kind: FieldKind::Combo(align_options),
                        default: default_alignment,
                    },
                ],
                Some(Box::new(validate) as Validator),
            )
        };
        let spec = DialogSpec {
            title: s.create_title.to_string(),
            fields,
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate,
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Some(size_bytes) = ops::parse_mib(&values[0]) else {
            return;
        };
        let alignment = ops::parse_u64_text(&values[3]).unwrap_or(ops::MIB);
        let mut options = CreatePartitionOptions::new(size_bytes).with_alignment(alignment);
        if disk.scheme == Scheme::Mbr {
            let Some(mbr_type) = ops::parse_mbr_type(&values[1]) else {
                return;
            };
            options = options
                .with_mbr_type(mbr_type)
                .with_logical(bool_value(&values[2]));
        } else {
            let name = values[1].trim();
            if !name.is_empty() {
                options = options.with_name(name);
            }
            if let Some(guid) = gpt::parse_guid(&values[2]) {
                options = options.with_gpt_type_guid(guid);
            }
        }
        self.enqueue_operation(
            OfflineOperation::CreatePartition {
                disk: reference,
                options,
            },
        );
    }

    fn action_resize(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
        let size_error = s.invalid_size.to_string();
        let validate = move |values: &[String]| {
            if ops::parse_mib(values.first().map(String::as_str).unwrap_or("")).is_none() {
                return Err(size_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title: sfmt(s.resize_title, &[partition.number.to_string()]),
            fields: vec![FieldSpec {
                label: s.new_size_mib.to_string(),
                kind: FieldKind::Text,
                default: format!("{}", (partition.size_bytes / ops::MIB).max(1)),
            }],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Some(new_size_bytes) = ops::parse_mib(&values[0]) else {
            return;
        };
        self.start_operation(OfflineOperation::ResizePartition {
            disk: reference,
            partition: partition.number,
            new_size_bytes,
            table_only: false,
        });
    }

    fn action_format(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let fs_options = vec![
            ComboOption {
                label: "NTFS".to_string(),
                value: "ntfs".to_string(),
            },
            ComboOption {
                label: "FAT32".to_string(),
                value: "fat32".to_string(),
            },
            ComboOption {
                label: "exFAT".to_string(),
                value: "exfat".to_string(),
            },
        ];
        let spec = DialogSpec {
            title: sfmt(s.format_title, &[partition.number.to_string()]),
            fields: vec![
                FieldSpec {
                    label: s.filesystem.to_string(),
                    kind: FieldKind::Combo(fs_options),
                    default: "ntfs".to_string(),
                },
                FieldSpec {
                    label: s.volume_label.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
                FieldSpec {
                    label: s.quick_format.to_string(),
                    kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                    default: "true".to_string(),
                },
                FieldSpec {
                    label: s.force_dismount.to_string(),
                    kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                    default: "false".to_string(),
                },
                FieldSpec {
                    label: s.close_handles.to_string(),
                    kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                    default: "false".to_string(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: None,
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let confirm_text = sfmt(
            s.confirm_format,
            &[
                partition.number.to_string(),
                format_size(partition.size_bytes),
            ],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::FormatPartition {
            disk: reference,
            partition: partition.number,
            filesystem: values[0].clone(),
            label: values[1].trim().to_string(),
            quick: bool_value(&values[2]),
            force_dismount: bool_value(&values[3]),
            close_handles: bool_value(&values[4]),
        });
    }

    fn action_label(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
        let spec = DialogSpec {
            title: s.label_title.to_string(),
            fields: vec![FieldSpec {
                label: s.new_label.to_string(),
                kind: FieldKind::Text,
                default: String::new(),
            }],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: None,
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        self.start_operation(OfflineOperation::SetLabel {
            disk: reference,
            partition: partition.number,
            label: values[0].trim().to_string(),
        });
    }

    fn action_letter(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
        let letter_error = s.invalid_letter.to_string();
        let validate = move |values: &[String]| {
            if ops::parse_letter(values.first().map(String::as_str).unwrap_or("")).is_err() {
                return Err(letter_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title: s.letter_title.to_string(),
            fields: vec![FieldSpec {
                label: s.drive_letter.to_string(),
                kind: FieldKind::Text,
                default: String::new(),
            }],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Ok(letter) = ops::parse_letter(&values[0]) else {
            return;
        };
        self.start_operation(OfflineOperation::SetLetter {
            disk: reference,
            partition: partition.number,
            letter,
        });
    }

    fn action_delete(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
        let confirm_text = sfmt(s.confirm_delete, &[partition.number.to_string()]);
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.enqueue_operation(
            OfflineOperation::DeletePartition {
                disk: reference,
                partition: partition.number,
            },
        );
        self.selected = None;
        self.relayout();
        self.invalidate();
    }

    fn action_convert(&mut self, disk_index: u32, target: Scheme) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
        let target_label = target.label(self.lang);
        let confirm_text = sfmt(
            s.confirm_convert,
            &[disk.index.to_string(), target_label.to_string()],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        let scheme = match target {
            Scheme::Gpt => "gpt",
            _ => "mbr",
        };
        self.start_operation(OfflineOperation::ConvertScheme {
            disk: reference,
            scheme: scheme.to_string(),
        });
    }

    fn action_format_disk(&mut self, disk_index: u32, scheme: Scheme) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let scheme_text = match scheme {
            Scheme::Gpt => "gpt",
            _ => "mbr",
        };
        let target_label = match scheme {
            Scheme::Gpt => "GPT",
            _ => "MBR",
        };
        let confirm_text = sfmt(
            s.confirm_format_disk,
            &[disk.index.to_string(), target_label.to_string()],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::FormatDisk {
            disk: reference,
            scheme: scheme_text.to_string(),
        });
    }

    fn action_repair_boot(&mut self, disk_index: u32) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let part_error = s.invalid_partition.to_string();
        let dir_error = s.invalid_windows_dir.to_string();
        let validate = move |values: &[String]| {
            let partition_text = values.first().map(String::as_str).unwrap_or("").trim();
            if !partition_text.is_empty()
                && (partition_text
                    .parse::<u32>()
                    .ok()
                    .is_none_or(|number| number == 0))
            {
                return Err(part_error.clone());
            }
            let windows_dir = values.get(1).map(String::as_str).unwrap_or("").trim();
            if !windows_dir.is_empty() && !Path::new(windows_dir).exists() {
                return Err(dir_error.clone());
            }
            Ok(())
        };
        let firmware_options = vec![
            ComboOption {
                label: s.firmware_auto.to_string(),
                value: String::new(),
            },
            ComboOption {
                label: "UEFI".to_string(),
                value: "uefi".to_string(),
            },
            ComboOption {
                label: "BIOS".to_string(),
                value: "bios".to_string(),
            },
            ComboOption {
                label: s.firmware_all.to_string(),
                value: "all".to_string(),
            },
        ];
        let spec = DialogSpec {
            title: sfmt(s.repair_boot_title, &[disk.index.to_string()]),
            fields: vec![
                FieldSpec {
                    label: s.windows_partition_optional.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
                FieldSpec {
                    label: s.windows_dir_optional.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
                FieldSpec {
                    label: s.firmware.to_string(),
                    kind: FieldKind::Combo(firmware_options),
                    default: String::new(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let windows_partition = {
            let text = values[0].trim();
            if text.is_empty() {
                None
            } else {
                text.parse::<u32>().ok().filter(|number| *number > 0)
            }
        };
        let windows_dir = {
            let text = values[1].trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        };
        let firmware = {
            let text = values[2].trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        };
        let firmware_label = match firmware.as_deref() {
            Some("uefi") => "UEFI".to_string(),
            Some("bios") => "BIOS".to_string(),
            Some("all") => s.firmware_all.to_string(),
            _ => s.firmware_auto.to_string(),
        };
        let confirm_text = sfmt(
            s.confirm_repair_boot,
            &[disk.index.to_string(), firmware_label],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::RepairBoot {
            disk: reference,
            windows_partition,
            windows_dir,
            firmware,
        });
    }

    fn action_clone_disk(&mut self, disk_index: u32) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let destinations = disk_options(&self.disks, self.lang, Some(disk.index));
        if destinations.is_empty() {
            let message = s.no_destination.to_string();
            let title = s.error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        }
        let default_dest = destinations[0].value.clone();
        let boot_disk = ops::is_boot_disk(&disk);
        let resizable = ops::clone_resizable_partitions(&disk);
        let default_weights = ops::default_clone_share_weights(&resizable);
        let share_count = resizable.len();
        let default_preserve = if boot_disk { "true" } else { "false" }.to_string();
        let dest_error = s.no_destination.to_string();
        let boot_error = s.boot_clone_error.to_string();
        let share_error = s.clone_share_error.to_string();
        let share_numbers: Vec<u32> = resizable.iter().map(|partition| partition.number).collect();
        let share_numbers_for_validate = share_numbers.clone();
        let issue_ntfs_shrink = s.clone_issue_ntfs_shrink;
        let issue_ntfs_grow = s.clone_issue_ntfs_grow;
        let issue_exfat_tail = s.clone_issue_exfat_tail;
        let issue_unsupported = s.clone_issue_unsupported;
        let preview_error = s.clone_preview_error;
        let validate = move |values: &[String]| {
            if values.first().is_none_or(|value| value.is_empty()) {
                return Err(dest_error.clone());
            }
            let preserve = bool_value(values.get(1).map(String::as_str).unwrap_or(""));
            let force = bool_value(values.get(2).map(String::as_str).unwrap_or(""));
            if boot_disk && !preserve && !force {
                return Err(boot_error.clone());
            }
            let resize_enabled = bool_value(values.get(3).map(String::as_str).unwrap_or(""));
            if resize_enabled && share_count > 1 {
                let mut total = 0u64;
                for index in 0..share_count {
                    let Some(weight) = values
                        .get(4 + index)
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .filter(|weight| *weight <= 100)
                    else {
                        return Err(share_error.clone());
                    };
                    total += weight;
                }
                if total == 0 {
                    return Err(share_error.clone());
                }
            }
            if resize_enabled {
                let Some(dest_index) = values[0].trim().parse::<u32>().ok() else {
                    return Err(dest_error.clone());
                };
                let mut shares = Vec::new();
                if share_count > 1 {
                    for (index, partition_number) in share_numbers_for_validate.iter().enumerate() {
                        let weight = values
                            .get(4 + index)
                            .and_then(|value| value.trim().parse::<u64>().ok())
                            .unwrap_or(0);
                        shares.push(partwin_core::CloneDiskPartitionShare {
                            partition_number: *partition_number,
                            weight,
                        });
                    }
                }
                let options = partwin_core::CloneDiskResizeOptions {
                    resize_partitions: true,
                    shares,
                };
                let preview = partwin_core::preview_clone_disk_with_options(
                    &partwin_core::CloneLocation::Physical(disk_index),
                    &partwin_core::CloneLocation::Physical(dest_index),
                    !preserve,
                    &options,
                )
                .map_err(|err| sfmt(preview_error, &[err.to_string()]))?;
                if let Some((partition, issue)) = preview.layout.iter().find_map(|partition| {
                    partition
                        .resize_issue
                        .as_ref()
                        .map(|issue| (partition.partition_number, issue.clone()))
                }) {
                    let template = match issue.as_str() {
                        "ntfs_shrink" => issue_ntfs_shrink,
                        "ntfs_image_grow" => issue_ntfs_grow,
                        "exfat_tail" => issue_exfat_tail,
                        _ => issue_unsupported,
                    };
                    return Err(sfmt(template, &[partition.to_string()]));
                }
            }
            Ok(())
        };
        let mut fields = vec![
            FieldSpec {
                label: s.destination_disk.to_string(),
                kind: FieldKind::Combo(destinations),
                default: default_dest,
            },
            FieldSpec {
                label: s.preserve_ids.to_string(),
                kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                default: default_preserve,
            },
            FieldSpec {
                label: s.force_new_ids.to_string(),
                kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                default: "false".to_string(),
            },
            FieldSpec {
                label: s.clone_resize_partitions.to_string(),
                kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                default: "true".to_string(),
            },
        ];
        if share_count > 1 {
            for (index, partition) in resizable.iter().enumerate() {
                fields.push(FieldSpec {
                    label: sfmt(
                        s.clone_share_percent,
                        &[partition.number.to_string(), partition.label(self.lang)],
                    ),
                    kind: FieldKind::Text,
                    default: default_weights
                        .get(index)
                        .copied()
                        .unwrap_or(0)
                        .to_string(),
                });
            }
        }
        let spec = DialogSpec {
            title: sfmt(s.clone_disk_title, &[disk.index.to_string()]),
            fields,
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Some(dest) = self
            .disks
            .iter()
            .find(|candidate| candidate.index.to_string() == values[0])
            .cloned()
        else {
            return;
        };
        let Some(dest_reference) = require_disk_ref(self.hwnd, &dest, s) else {
            return;
        };
        let preserve = bool_value(&values[1]);
        let force = bool_value(&values[2]);
        let resize_enabled = bool_value(&values[3]);
        let mut shares = Vec::new();
        if resize_enabled && share_count > 1 {
            for (index, partition_number) in share_numbers.iter().enumerate() {
                let weight = values
                    .get(4 + index)
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                shares.push(partwin_core::CloneDiskPartitionShare {
                    partition_number: *partition_number,
                    weight,
                });
            }
        }
        let source_desc = format!(
            "{} ({})",
            disk.name(self.lang),
            format_size(disk.size_bytes)
        );
        let confirm_text = sfmt(s.confirm_clone_disk, &[source_desc]);
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::CloneDisk {
            source_disk: reference,
            dest_disk: dest_reference,
            new_ids: !preserve,
            force_new_ids: force,
            resize_partitions: resize_enabled,
            shares,
        });
    }

    fn action_backup(&mut self, disk_index: u32, partition: Option<PartitionView>) {
        let Some(disk) = self
            .disks
            .iter()
            .find(|disk| disk.index == disk_index)
            .cloned()
        else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let title = match &partition {
            Some(part) => sfmt(s.backup_partition_title, &[part.number.to_string()]),
            None => sfmt(s.backup_disk_title, &[disk.index.to_string()]),
        };
        let file_error = s.invalid_file.to_string();
        let validate = move |values: &[String]| {
            if values.first().is_none_or(|value| value.trim().is_empty()) {
                return Err(file_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title,
            fields: vec![
                FieldSpec {
                    label: s.backup_file.to_string(),
                    kind: FieldKind::FileSave {
                        title: s.backup_file.to_string(),
                        filter: s.filter_backups.to_string(),
                        default_extension: "pwb".to_string(),
                    },
                    default: String::new(),
                },
                FieldSpec {
                    label: s.compress_chunks.to_string(),
                    kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                    default: "true".to_string(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let file = values[0].trim().to_string();
        let compress = bool_value(&values[1]);
        self.start_operation(OfflineOperation::Backup {
            source_disk: reference,
            partition: partition.map(|part| part.number),
            file,
            compress,
        });
    }

    fn action_move(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let size_error = s.invalid_size.to_string();
        let validate = move |values: &[String]| match ops::parse_mib(
            values.first().map(String::as_str).unwrap_or(""),
        ) {
            Some(bytes) if bytes <= i64::MAX as u64 => Ok(()),
            _ => Err(size_error.clone()),
        };
        let direction_options = vec![
            ComboOption {
                label: s.direction_forward.to_string(),
                value: "forward".to_string(),
            },
            ComboOption {
                label: s.direction_backward.to_string(),
                value: "backward".to_string(),
            },
        ];
        let spec = DialogSpec {
            title: sfmt(s.move_title, &[partition.number.to_string()]),
            fields: vec![
                FieldSpec {
                    label: s.move_offset.to_string(),
                    kind: FieldKind::Text,
                    default: "1024".to_string(),
                },
                FieldSpec {
                    label: s.direction.to_string(),
                    kind: FieldKind::Combo(direction_options),
                    default: "forward".to_string(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Some(bytes) = ops::parse_mib(&values[0]) else {
            return;
        };
        let delta = if values[1] == "backward" {
            -(bytes as i64)
        } else {
            bytes as i64
        };
        self.enqueue_operation(
            OfflineOperation::MovePartition {
                disk: reference,
                partition: partition.number,
                delta_bytes: delta,
            },
        );
    }

    fn action_clone_partition(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        if partition.is_extended {
            return;
        }
        let s = self.s();
        let Some(source_reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let destinations = disk_options(&self.disks, self.lang, Some(disk.index));
        if destinations.is_empty() {
            let message = s.no_destination.to_string();
            let title = s.error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        }
        let default_dest = destinations[0].value.clone();
        let dest_error = s.no_destination.to_string();
        let part_error = s.invalid_dest_partition.to_string();
        let validate = move |values: &[String]| {
            if values.first().is_none_or(|value| value.is_empty()) {
                return Err(dest_error.clone());
            }
            let partition_text = values.get(1).map(String::as_str).unwrap_or("").trim();
            if !partition_text.is_empty()
                && partition_text
                    .parse::<u32>()
                    .ok()
                    .is_none_or(|number| number == 0)
            {
                return Err(part_error.clone());
            }
            Ok(())
        };
        let spec = DialogSpec {
            title: sfmt(s.clone_title, &[partition.number.to_string()]),
            fields: vec![
                FieldSpec {
                    label: s.destination_disk.to_string(),
                    kind: FieldKind::Combo(destinations),
                    default: default_dest,
                },
                FieldSpec {
                    label: s.dest_partition_optional.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
                FieldSpec {
                    label: s.clone_partition_name.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
                },
            ],
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate: Some(Box::new(validate)),
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let Some(dest) = self
            .disks
            .iter()
            .find(|candidate| candidate.index.to_string() == values[0])
            .cloned()
        else {
            return;
        };
        let Some(dest_reference) = require_disk_ref(self.hwnd, &dest, s) else {
            return;
        };
        let dest_partition = {
            let text = values[1].trim();
            if text.is_empty() {
                None
            } else {
                text.parse::<u32>().ok().filter(|number| *number > 0)
            }
        };
        let name = {
            let text = values[2].trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        };
        let dest_desc = format!(
            "{} ({})",
            dest.name(self.lang),
            format_size(dest.size_bytes)
        );
        let confirm_text = sfmt(
            s.confirm_clone_partition,
            &[
                partition.number.to_string(),
                format_size(partition.size_bytes),
                dest_desc,
            ],
        );
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        self.start_operation(OfflineOperation::ClonePartition {
            source_disk: source_reference,
            source_partition: partition.number,
            dest_disk: dest_reference,
            dest_partition,
            name,
        });
    }

    fn action_edit(&mut self) {
        let Some((disk, partition)) = self.selected_disk_partition() else {
            return;
        };
        let s = self.s();
        let Some(reference) = require_disk_ref(self.hwnd, &disk, s) else {
            return;
        };
        let (fields, validate, is_gpt): (Vec<FieldSpec>, Option<Validator>, bool) = match disk
            .scheme
        {
            Scheme::Gpt => {
                let gpt = gpt_options(self.lang);
                let default_gpt = if gpt.iter().any(|option| option.value == partition.type_id) {
                    partition.type_id.clone()
                } else {
                    gpt[0].value.clone()
                };
                let attr_error = s.invalid_attributes.to_string();
                let validate = move |values: &[String]| {
                    if ops::parse_u64_text(values.get(2).map(String::as_str).unwrap_or(""))
                        .is_none()
                    {
                        return Err(attr_error.clone());
                    }
                    Ok(())
                };
                (
                    vec![
                        FieldSpec {
                            label: s.edit_name.to_string(),
                            kind: FieldKind::Text,
                            default: partition.name.clone().unwrap_or_default(),
                        },
                        FieldSpec {
                            label: s.gpt_type.to_string(),
                            kind: FieldKind::Combo(gpt),
                            default: default_gpt,
                        },
                        FieldSpec {
                            label: s.edit_attributes.to_string(),
                            kind: FieldKind::Text,
                            default: format!("0x{:X}", partition.attributes.unwrap_or(0)),
                        },
                        FieldSpec {
                            label: s.edit_hidden.to_string(),
                            kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                            default: if partition.hidden { "true" } else { "false" }.to_string(),
                        },
                    ],
                    Some(Box::new(validate) as Validator),
                    true,
                )
            }
            Scheme::Mbr => {
                let type_error = s.invalid_mbr_type.to_string();
                let validate = move |values: &[String]| {
                    if ops::parse_mbr_type(values.first().map(String::as_str).unwrap_or(""))
                        .is_none()
                    {
                        return Err(type_error.clone());
                    }
                    Ok(())
                };
                let mut fields = vec![FieldSpec {
                    label: s.edit_mbr_type.to_string(),
                    kind: FieldKind::Text,
                    default: partition.type_id.clone(),
                }];
                if partition.number <= 4 {
                    fields.push(FieldSpec {
                        label: s.edit_active.to_string(),
                        kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                        default: if partition.active == Some(true) {
                            "true"
                        } else {
                            "false"
                        }
                        .to_string(),
                    });
                }
                fields.push(FieldSpec {
                    label: s.edit_hidden.to_string(),
                    kind: FieldKind::Combo(yes_no((s.yes, s.no))),
                    default: if partition.hidden { "true" } else { "false" }.to_string(),
                });
                (fields, Some(Box::new(validate) as Validator), false)
            }
            Scheme::Unknown => return,
        };
        let spec = DialogSpec {
            title: sfmt(s.edit_title, &[partition.number.to_string()]),
            fields,
            ok: s.ok.to_string(),
            cancel: s.cancel.to_string(),
            error_title: s.error_title.to_string(),
            validate,
        };
        let Some(values) = self.open_dialog(spec) else {
            return;
        };
        let update = if is_gpt {
            let Some(guid) = gpt::parse_guid(&values[1]) else {
                return;
            };
            let Some(attributes) = ops::parse_u64_text(&values[2]) else {
                return;
            };
            PartitionMetadataUpdate {
                name: Some(values[0].trim().to_string()),
                gpt_type_guid: Some(guid),
                attributes: Some(attributes),
                mbr_type: None,
                active: None,
                hidden: Some(bool_value(&values[3])),
            }
        } else {
            let Some(mbr_type) = ops::parse_mbr_type(&values[0]) else {
                return;
            };
            let primary = partition.number <= 4;
            let (active, hidden_index) = if primary {
                (Some(bool_value(&values[1])), 2)
            } else {
                (None, 1)
            };
            PartitionMetadataUpdate {
                name: None,
                gpt_type_guid: None,
                attributes: None,
                mbr_type: Some(mbr_type),
                active,
                hidden: Some(bool_value(&values[hidden_index])),
            }
        };
        self.enqueue_operation(
            OfflineOperation::EditPartition {
                disk: reference,
                partition: partition.number,
                update,
            },
        );
    }

    fn build_plan_groups(&self) -> Result<Vec<PlanGroup>, String> {
        let mut groups: Vec<PlanGroup> = Vec::new();
        for entry in &self.queue.operations {
            if !matches!(entry.state, OfflineState::Pending | OfflineState::Running) {
                continue;
            }
            let Some(operation) = offline_to_plan(&entry.operation) else {
                return Err(self.s().queue_not_transactional.to_string());
            };
            let Some(reference) = ops::operation_disk(&entry.operation) else {
                return Err(self.s().queue_disk_missing.to_string());
            };
            let Some(disk) = self
                .disks
                .iter()
                .find(|disk| disk.reference.as_ref() == Some(reference))
            else {
                return Err(self.s().queue_disk_missing.to_string());
            };
            if let Some(group) = groups
                .iter_mut()
                .find(|group| group.disk_index == disk.index)
            {
                group.operations.push(operation);
                group.ids.push(entry.id);
            } else {
                groups.push(PlanGroup {
                    disk_index: disk.index,
                    operations: vec![operation],
                    ids: vec![entry.id],
                });
            }
        }
        Ok(groups)
    }

    fn start_operation(&mut self, operation: OfflineOperation) {
        if self.busy {
            return;
        }
        let path = self.queue_path.clone();
        let progress_path = path.with_file_name("progress.json");
        let _ = std::fs::remove_file(&progress_path);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel_flag.clone();
        let shared = Arc::new(Mutex::new(WorkerState {
            done: false,
            outcome: None,
            completed_ids: Vec::new(),
            direct: true,
            log: Vec::new(),
        }));
        let worker_shared = shared.clone();
        let log_path = path.with_file_name("gui.log");
        let label = ops::operation_label(&operation, self.lang);
        std::thread::spawn(move || {
            let mut last_write = std::time::Instant::now();
            let mut last_done = 0u64;
            let mut progress = |done: u64, total: u64| {
                let now = std::time::Instant::now();
                if done == total
                    || done.saturating_sub(last_done) >= 64 * 1024 * 1024
                    || now.duration_since(last_write) >= std::time::Duration::from_millis(250)
                {
                    write_progress(&progress_path, done, total);
                    last_done = done;
                    last_write = now;
                }
            };
            let outcome = execute_offline_operation(&operation, &mut progress, &|| {
                worker_cancel.load(Ordering::SeqCst)
            })
            .map_err(|err| err.to_string());
            let log_line = match &outcome {
                Ok(summary) => format!("{label}: {summary}"),
                Err(err) => format!("{label}: {err}"),
            };
            append_log(&log_path, &log_line);
            if let Ok(mut state) = worker_shared.lock() {
                state.done = true;
                state.outcome = Some(outcome);
            }
        });
        self.worker = Some(shared);
        self.cancel_flag = Some(cancel_flag);
        self.cancel_token = None;
        self.progress = None;
        self.busy = true;
        self.status = self.s().running_operation.to_string();
        self.error = None;
        self.notice = None;
        self.hover = None;
        self.relayout();
        self.invalidate();
        unsafe {
            SetTimer(self.hwnd, TIMER_WORKER, 100, None);
        }
    }

    fn action_apply(&mut self) {
        let pending = self.queue.pending_count();
        if pending == 0 {
            return;
        }
        let groups = match self.build_plan_groups() {
            Ok(groups) if !groups.is_empty() => groups,
            Ok(_) => return,
            Err(message) => {
                self.error = Some(message);
                self.notice = None;
                self.status.clear();
                self.invalidate();
                return;
            }
        };
        let s = self.s();
        let confirm_text = sfmt(s.confirm_apply, &[pending.to_string()]);
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        let path = self.queue_path.clone();
        let progress_path = path.with_file_name("progress.json");
        let _ = std::fs::remove_file(&progress_path);
        let cancel_token = CancelToken::new();
        let worker_token = cancel_token.clone();
        let shared = Arc::new(Mutex::new(WorkerState {
            done: false,
            outcome: None,
            completed_ids: Vec::new(),
            direct: false,
            log: Vec::new(),
        }));
        let worker_shared = shared.clone();
        let log_path = path.with_file_name("gui.log");
        let total_ops: usize = groups.iter().map(|group| group.operations.len()).sum();
        std::thread::spawn(move || {
            let mut completed_ids = Vec::new();
            let mut completed_ops = 0usize;
            let mut outcome: Result<String, String> = Ok(String::new());
            let mut last_write = std::time::Instant::now();
            for group in groups {
                let base_index = completed_ops;
                let mut progress = |event: PlanProgress| {
                    let (done, total) = if event.total_bytes > 0 {
                        (event.completed_bytes, event.total_bytes)
                    } else {
                        let done = (base_index
                            + event.operation_index
                            + usize::from(event.phase == "done"))
                            as u64;
                        (done.min(total_ops as u64), total_ops.max(1) as u64)
                    };
                    let now = std::time::Instant::now();
                    if done == total
                        || now.duration_since(last_write) >= std::time::Duration::from_millis(100)
                    {
                        write_progress(&progress_path, done, total);
                        last_write = now;
                    }
                };
                match partwin_core::service::apply_physical_plan(
                    group.disk_index,
                    &group.operations,
                    &mut progress,
                    &worker_token,
                ) {
                    Ok(()) => {
                        append_log(
                            &log_path,
                            &format!(
                                "plan aplicado en disco {} ({} operaciones)",
                                group.disk_index,
                                group.operations.len()
                            ),
                        );
                        completed_ops += group.operations.len();
                        completed_ids.extend(group.ids);
                    }
                    Err(err) => {
                        outcome = Err(err.to_string());
                        break;
                    }
                }
            }
            if outcome.is_ok() {
                outcome = Ok(format!("{completed_ops} operaciones aplicadas"));
            }
            if let Ok(mut state) = worker_shared.lock() {
                state.done = true;
                state.completed_ids = completed_ids;
                state.outcome = Some(outcome);
            }
        });
        self.worker = Some(shared);
        self.cancel_token = Some(cancel_token);
        self.cancel_flag = None;
        self.progress = None;
        self.busy = true;
        self.status = self.s().applying.to_string();
        self.error = None;
        self.notice = None;
        self.hover = None;
        self.relayout();
        self.invalidate();
        unsafe {
            SetTimer(self.hwnd, TIMER_WORKER, 100, None);
        }
    }

    fn on_timer(&mut self) {
        let Some(shared) = self.worker.clone() else {
            return;
        };
        let (done, last_log, outcome, completed_ids, direct) = {
            let Ok(mut state) = shared.lock() else {
                return;
            };
            if state.done {
                (
                    true,
                    state.log.last().cloned(),
                    state.outcome.take(),
                    std::mem::take(&mut state.completed_ids),
                    state.direct,
                )
            } else {
                (
                    false,
                    state.log.last().cloned(),
                    None,
                    Vec::new(),
                    state.direct,
                )
            }
        };
        if !done {
            let progress_path = self.queue_path.with_file_name("progress.json");
            self.progress = std::fs::read(&progress_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<OfflineProgress>(&bytes).ok());
            if let Some(last) = last_log
                && self.status != last
            {
                self.status = last;
            }
            self.invalidate();
            return;
        }
        unsafe {
            KillTimer(self.hwnd, TIMER_WORKER);
        }
        let _ = std::fs::remove_file(self.queue_path.with_file_name("progress.json"));
        let cancel_requested = self
            .cancel_flag
            .take()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
            || self
                .cancel_token
                .take()
                .is_some_and(|token| token.is_cancelled());
        self.progress = None;
        self.busy = false;
        self.worker = None;
        let applied_count = completed_ids.len();
        if !completed_ids.is_empty() {
            self.queue
                .operations
                .retain(|entry| !completed_ids.contains(&entry.id));
            if let Err(err) = self.persist_queue() {
                let message = sfmt(self.s().status_queue_error, &[err]);
                self.error = Some(message);
            }
        }
        let s = self.s();
        match outcome {
            Some(Ok(_message)) => {
                self.error = None;
                if direct {
                    self.notice = Some(s.operation_done.to_string());
                } else {
                    let template = if applied_count == 1 {
                        s.status_applied_one
                    } else {
                        s.status_applied_many
                    };
                    self.notice = Some(sfmt(template, &[applied_count.to_string()]));
                }
                self.status.clear();
                self.refresh_disks(false);
            }
            Some(Err(err)) => {
                if cancel_requested {
                    self.notice = Some(s.status_cancelled.to_string());
                    self.error = None;
                } else {
                    let template = if direct {
                        s.status_operation_failed
                    } else {
                        s.status_apply_failed
                    };
                    let message = sfmt(template, &[err]);
                    self.error = Some(message);
                    self.notice = None;
                }
                self.status.clear();
                self.refresh_disks(false);
            }
            None => {}
        }
        self.relayout();
        self.invalidate();
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = lparam as *const CREATESTRUCTW;
        if !create.is_null() {
            let state = unsafe { (*create).lpCreateParams } as *mut AppState;
            if !state.is_null() {
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
                }
            }
        }
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState };
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *state_ptr };
    match msg {
        WM_CREATE => {
            state.init(hwnd);
            0
        }
        WM_SIZE => {
            state.client_width = (lparam & 0xFFFF) as i32;
            state.client_height = ((lparam >> 16) & 0xFFFF) as i32;
            state.relayout();
            state.invalidate();
            0
        }
        WM_GETMINMAXINFO => {
            let info = lparam as *mut MINMAXINFO;
            if !info.is_null() {
                unsafe {
                    (*info).ptMinTrackSize.x = 920;
                    (*info).ptMinTrackSize.y = 560;
                }
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut paint = unsafe { std::mem::zeroed::<PAINTSTRUCT>() };
            let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
            if !hdc.is_null() {
                state.paint(hdc);
                unsafe {
                    EndPaint(hwnd, &paint);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_point(lparam);
            state.on_mouse_move(x, y);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            state.on_lbutton_down(x, y);
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_point(lparam);
            state.on_lbutton_up(x, y);
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            state.on_wheel(delta);
            0
        }
        WM_VSCROLL => {
            state.on_vscroll(wparam);
            0
        }
        WM_KEYDOWN => {
            state.on_keydown(wparam as u32);
            0
        }
        WM_TIMER => {
            if wparam == TIMER_WORKER {
                state.on_timer();
            }
            0
        }
        WM_CAPTURECHANGED => {
            state.on_capture_lost();
            0
        }
        WM_CLOSE => {
            state.on_close();
            0
        }
        WM_DESTROY => {
            state.on_destroy();
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => {
            let _ = WM_APP;
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn main() {
    let lang = i18n::system_language();
    let title = wide(i18n::strings(lang).window_title);
    let class = wide(MAIN_CLASS);
    let state = Box::into_raw(Box::new(AppState::new()));
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            drop(Box::from_raw(state));
            return;
        }
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VSCROLL,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1000,
            720,
            null_mut(),
            null_mut(),
            hinstance,
            state as *mut c_void,
        );
        if hwnd.is_null() {
            drop(Box::from_raw(state));
            return;
        }
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(Box::from_raw(state));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partwin_core::offline::OfflineDiskRef;

    fn disk_ref() -> OfflineDiskRef {
        OfflineDiskRef::Unknown {
            index: 0,
            size_bytes: 1024,
        }
    }

    #[test]
    fn offline_plan_conversion_matches_desktop_plan_ops() {
        let create = OfflineOperation::CreatePartition {
            disk: disk_ref(),
            options: CreatePartitionOptions::new(4096),
        };
        assert!(matches!(
            offline_to_plan(&create),
            Some(PlanOperation::Create(_))
        ));
        let delete = OfflineOperation::DeletePartition {
            disk: disk_ref(),
            partition: 2,
        };
        assert!(matches!(
            offline_to_plan(&delete),
            Some(PlanOperation::Delete {
                partition_number: 2
            })
        ));
        let edit = OfflineOperation::EditPartition {
            disk: disk_ref(),
            partition: 1,
            update: PartitionMetadataUpdate::default(),
        };
        assert!(matches!(
            offline_to_plan(&edit),
            Some(PlanOperation::Edit { .. })
        ));
        let move_op = OfflineOperation::MovePartition {
            disk: disk_ref(),
            partition: 1,
            delta_bytes: 1024,
        };
        assert!(matches!(
            offline_to_plan(&move_op),
            Some(PlanOperation::Move {
                delta_bytes: 1024,
                ..
            })
        ));
        let format = OfflineOperation::SetLabel {
            disk: disk_ref(),
            partition: 1,
            label: "X".to_string(),
        };
        assert!(offline_to_plan(&format).is_none());
    }
}
