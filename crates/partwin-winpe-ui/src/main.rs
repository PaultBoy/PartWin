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
use std::sync::{Arc, Mutex};

use partwin_core::CreatePartitionOptions;
use partwin_core::offline::{
    OfflineOperation, OfflineQueue, OfflineRunOptions, OfflineState, run_offline_queue,
};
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
    DialogSpec, FieldKind, FieldSpec, Validator, confirm, error_box, input_dialog,
};
use crate::i18n::sfmt;
use crate::ops::{DiskView, PartitionView, Scheme, format_size};
use crate::ui::{Action, AppState, DragState, TIMER_WORKER, WorkerState, rect_contains};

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
            let is_header = matches!(button.action, Action::Refresh | Action::Reboot);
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
        let next_hover = if rect_contains(&self.layout.viewport, x, y)
            || self.layout.buttons.iter().any(|button| {
                matches!(button.action, Action::Refresh | Action::Reboot)
                    && rect_contains(&button.rect, x, y)
            }) {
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
        if self.busy {
            return;
        }
        if let Some(action) = self.button_at(x, y) {
            self.handle_action(action);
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
            let Some(original) = disk
                .partitions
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
                    original_offset: original.offset_bytes,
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
            let total = drag.origin_offset as i128 + drag.delta_bytes as i128
                - drag.original_offset as i128;
            if total != 0 {
                let Some(disk) = self.disks.iter().find(|disk| disk.index == drag.disk_index)
                else {
                    return;
                };
                let Some(reference) = disk.reference.clone() else {
                    let message = self.s().no_disk_ref.to_string();
                    let title = self.s().error_title.to_string();
                    error_box(self.hwnd, &message, &title);
                    return;
                };
                self.enqueue_operation(
                    OfflineOperation::MovePartition {
                        disk: reference,
                        partition: drag.partition_number,
                        delta_bytes: total.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                    },
                    true,
                );
            }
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

    fn enqueue_operation(&mut self, operation: OfflineOperation, replace_move: bool) {
        if replace_move && let Some(reference) = ops::operation_disk(&operation).cloned() {
            self.queue.operations.retain(|entry| {
                let pending = matches!(entry.state, OfflineState::Pending | OfflineState::Running);
                let is_move = matches!(
                    &entry.operation,
                    OfflineOperation::MovePartition { disk, .. } if disk == &reference
                );
                !(pending && is_move)
            });
        }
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
        if self.busy {
            return;
        }
        match action {
            Action::Refresh => self.refresh_disks(true),
            Action::Reboot => self.action_reboot(),
            Action::Create(disk_index) => self.action_create(disk_index),
            Action::Convert { disk_index, target } => self.action_convert(disk_index, target),
            Action::Resize => self.action_resize(),
            Action::FormatFs => self.action_format(),
            Action::Label => self.action_label(),
            Action::Letter => self.action_letter(),
            Action::Delete => self.action_delete(),
            Action::ApplyQueue => self.action_apply(),
            Action::DiscardQueue => self.action_discard(),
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
        let Some(reference) = disk.reference.clone() else {
            let message = self.s().no_disk_ref.to_string();
            let title = self.s().error_title.to_string();
            error_box(self.hwnd, &message, &title);
            return;
        };
        let s = self.s();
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
                ],
                Some(Box::new(validate) as Validator),
            )
        } else {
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
        let mut options = CreatePartitionOptions::new(size_bytes);
        if disk.scheme == Scheme::Mbr {
            let Some(mbr_type) = ops::parse_mbr_type(&values[1]) else {
                return;
            };
            options = options.with_mbr_type(mbr_type);
        } else {
            let name = values[1].trim();
            if !name.is_empty() {
                options = options.with_name(name);
            }
        }
        self.enqueue_operation(
            OfflineOperation::CreatePartition {
                disk: reference,
                options,
            },
            false,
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
        self.enqueue_operation(
            OfflineOperation::ResizePartition {
                disk: reference,
                partition: partition.number,
                new_size_bytes,
                table_only: false,
            },
            false,
        );
    }

    fn action_format(&mut self) {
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
            title: sfmt(s.format_title, &[partition.number.to_string()]),
            fields: vec![
                FieldSpec {
                    label: s.filesystem.to_string(),
                    kind: FieldKind::Combo(vec![
                        "NTFS".to_string(),
                        "FAT32".to_string(),
                        "exFAT".to_string(),
                    ]),
                    default: "NTFS".to_string(),
                },
                FieldSpec {
                    label: s.volume_label.to_string(),
                    kind: FieldKind::Text,
                    default: String::new(),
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
        self.enqueue_operation(
            OfflineOperation::FormatPartition {
                disk: reference,
                partition: partition.number,
                filesystem: values[0].to_lowercase(),
                label: values[1].trim().to_string(),
                quick: true,
                force_dismount: true,
                close_handles: false,
            },
            false,
        );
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
        self.enqueue_operation(
            OfflineOperation::SetLabel {
                disk: reference,
                partition: partition.number,
                label: values[0].trim().to_string(),
            },
            false,
        );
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
        self.enqueue_operation(
            OfflineOperation::SetLetter {
                disk: reference,
                partition: partition.number,
                letter,
            },
            false,
        );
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
            false,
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
        self.enqueue_operation(
            OfflineOperation::ConvertScheme {
                disk: reference,
                scheme: scheme.to_string(),
            },
            false,
        );
    }

    fn action_apply(&mut self) {
        let pending = self.queue.pending_count();
        if pending == 0 {
            return;
        }
        let s = self.s();
        let confirm_text = sfmt(s.confirm_apply, &[pending.to_string()]);
        let title = s.confirm_title.to_string();
        if !confirm(self.hwnd, &confirm_text, &title, true) {
            return;
        }
        if let Err(err) = self.persist_queue() {
            let message = sfmt(self.s().status_queue_error, &[err]);
            self.error = Some(message);
            self.notice = None;
            self.invalidate();
            return;
        }
        let path = self.queue_path.clone();
        let shared = Arc::new(Mutex::new(WorkerState {
            done: false,
            outcome: None,
            queue_after: None,
            log: Vec::new(),
        }));
        let worker_shared = shared.clone();
        let log_path = path.with_file_name("gui.log");
        std::thread::spawn(move || {
            let options = OfflineRunOptions {
                queue_path: path.clone(),
                progress_path: Some(path.with_file_name("progress.json")),
                retry_failed: false,
                dry_run: false,
            };
            let mut log = |message: &str| {
                if let Ok(mut state) = worker_shared.lock() {
                    state.log.push(message.to_string());
                }
                append_log(&log_path, message);
            };
            let outcome = run_offline_queue(&options, &mut log).map_err(|err| err.to_string());
            let queue_after = OfflineQueue::load(&path).ok();
            if let Ok(mut state) = worker_shared.lock() {
                state.done = true;
                state.outcome = Some(outcome);
                state.queue_after = queue_after;
            }
        });
        self.worker = Some(shared);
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
        let (done, last_log, outcome, queue_after) = {
            let Ok(mut state) = shared.lock() else {
                return;
            };
            if state.done {
                (
                    true,
                    state.log.last().cloned(),
                    state.outcome.take(),
                    state.queue_after.take(),
                )
            } else {
                (false, state.log.last().cloned(), None, None)
            }
        };
        if !done {
            if let Some(last) = last_log
                && self.status != last
            {
                self.status = last;
                self.invalidate();
            }
            return;
        }
        unsafe {
            KillTimer(self.hwnd, TIMER_WORKER);
        }
        self.busy = false;
        self.worker = None;
        let s = self.s();
        match outcome {
            Some(Ok(report)) => {
                if report.failed > 0 || report.pending > 0 {
                    if let Some(queue) = queue_after {
                        self.queue = queue;
                    }
                    let detail = self
                        .queue
                        .operations
                        .iter()
                        .find(|entry| entry.state == OfflineState::Failed)
                        .and_then(|entry| entry.error.clone())
                        .or_else(|| {
                            self.queue
                                .operations
                                .iter()
                                .find(|entry| entry.state == OfflineState::Failed)
                                .and_then(|entry| entry.result.clone())
                        })
                        .or(last_log)
                        .unwrap_or_else(|| "error".to_string());
                    let message = sfmt(s.status_apply_failed, &[detail]);
                    self.error = Some(message);
                    self.notice = None;
                    self.status.clear();
                } else {
                    self.queue.operations.clear();
                    self.queue.next_id = 1;
                    if let Err(err) = self.persist_queue() {
                        let message = sfmt(s.status_queue_error, &[err]);
                        self.error = Some(message);
                        self.notice = None;
                    } else {
                        self.error = None;
                        let count = report.succeeded;
                        let template = if count == 1 {
                            s.status_applied_one
                        } else {
                            s.status_applied_many
                        };
                        self.notice = Some(sfmt(template, &[count.to_string()]));
                    }
                    self.status.clear();
                }
                self.refresh_disks(false);
            }
            Some(Err(err)) => {
                if let Some(queue) = queue_after {
                    self.queue = queue;
                }
                let message = sfmt(s.status_apply_failed, &[err]);
                self.error = Some(message);
                self.notice = None;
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
                    (*info).ptMinTrackSize.x = 900;
                    (*info).ptMinTrackSize.y = 620;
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
            1220,
            900,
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
