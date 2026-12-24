use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{HFONT, UpdateWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_OVERWRITEPROMPT,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowRect, GetWindowTextW, IDCANCEL, IDOK,
    IsDialogMessageW, IsWindow, LoadCursorW, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONWARNING, MB_OK,
    MB_YESNO, MessageBoxW, PostQuitMessage, RegisterClassExW, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE,
    WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const CLASS_NAME: &str = "PartWinInputDialog";
const STYLE_EDIT: u32 = WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32;
const STYLE_COMBO: u32 = WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST as u32;
const STYLE_BUTTON: u32 = WS_CHILD | WS_VISIBLE | WS_TABSTOP;
const STYLE_LABEL: u32 = WS_CHILD | WS_VISIBLE;

#[derive(Clone)]
pub struct ComboOption {
    pub label: String,
    pub value: String,
}

pub enum FieldKind {
    Text,
    Combo(Vec<ComboOption>),
    FileOpen {
        title: String,
        filter: String,
    },
    FileSave {
        title: String,
        filter: String,
        default_extension: String,
    },
}

pub struct FieldSpec {
    pub label: String,
    pub kind: FieldKind,
    pub default: String,
}

pub type Validator = Box<dyn Fn(&[String]) -> Result<(), String>>;

pub struct DialogSpec {
    pub title: String,
    pub fields: Vec<FieldSpec>,
    pub ok: String,
    pub cancel: String,
    pub error_title: String,
    pub validate: Option<Validator>,
}

enum Created {
    Text(HWND),
    Combo(HWND, Vec<ComboOption>),
    File {
        edit: HWND,
        save: bool,
        title: String,
        filter: String,
        default_extension: String,
    },
}

impl Created {
    fn value(&self) -> String {
        match self {
            Created::Text(edit) | Created::File { edit, .. } => control_text(*edit),
            Created::Combo(combo, options) => {
                let selected = unsafe { SendMessageW(*combo, CB_GETCURSEL, 0, 0) };
                if selected >= 0 {
                    options
                        .get(selected as usize)
                        .map(|option| option.value.clone())
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            }
        }
    }
}

fn pick_file(
    owner: HWND,
    save: bool,
    title: &str,
    filter: &str,
    default_extension: &str,
    initial: &str,
) -> Option<String> {
    let mut buffer = vec![0u16; 1024];
    for (slot, unit) in buffer.iter_mut().zip(initial.encode_utf16()) {
        *slot = unit;
    }
    let filter_wide: Vec<u16> = filter.encode_utf16().chain([0u16, 0u16]).collect();
    let title_wide = wide(title);
    let extension_wide = wide(default_extension);
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = owner;
    dialog.lpstrFilter = filter_wide.as_ptr();
    dialog.lpstrFile = buffer.as_mut_ptr();
    dialog.nMaxFile = buffer.len() as u32;
    dialog.lpstrTitle = title_wide.as_ptr();
    dialog.lpstrDefExt = extension_wide.as_ptr();
    dialog.Flags = OFN_EXPLORER
        | OFN_PATHMUSTEXIST
        | if save {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    let ok = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if ok == 0 {
        return None;
    }
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

struct DialogData {
    spec: DialogSpec,
    controls: Vec<Created>,
    done: bool,
    result: Option<Vec<String>>,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn control_text(hwnd: HWND) -> String {
    let mut buffer = vec![0u16; 2048];
    let len = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..len as usize])
}

unsafe fn dialog_user_data(hwnd: HWND) -> *mut DialogData {
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogData }
}

unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u16;
            let data = unsafe { &mut *dialog_user_data(hwnd) };
            let browse_base = 3000u16;
            if id >= browse_base && ((id - browse_base) as usize) < data.controls.len() {
                let index = (id - browse_base) as usize;
                let browse = match &data.controls[index] {
                    Created::File {
                        edit,
                        save,
                        title,
                        filter,
                        default_extension,
                    } => Some((
                        *edit,
                        *save,
                        title.clone(),
                        filter.clone(),
                        default_extension.clone(),
                    )),
                    _ => None,
                };
                if let Some((edit, save, title, filter, default_extension)) = browse {
                    let initial = control_text(edit);
                    if let Some(path) =
                        pick_file(hwnd, save, &title, &filter, &default_extension, &initial)
                    {
                        let wide_path = wide(&path);
                        unsafe {
                            SetWindowTextW(edit, wide_path.as_ptr());
                        }
                    }
                }
                return 0;
            }
            if id == IDOK as u16 {
                let values: Vec<String> = data.controls.iter().map(Created::value).collect();
                if let Some(validate) = &data.spec.validate
                    && let Err(message) = validate(&values)
                {
                    let text = wide(&message);
                    let title = wide(&data.spec.error_title);
                    unsafe {
                        MessageBoxW(hwnd, text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING);
                    }
                    return 0;
                }
                data.result = Some(values);
                data.done = true;
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            if id == IDCANCEL as u16 {
                data.done = true;
                unsafe {
                    DestroyWindow(hwnd);
                }
                return 0;
            }
            0
        }
        WM_CLOSE => {
            let data = unsafe { &mut *dialog_user_data(hwnd) };
            data.done = true;
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => 0,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_class() -> Result<(), String> {
    static READY: OnceLock<bool> = OnceLock::new();
    let ok = *READY.get_or_init(|| unsafe {
        let hinstance = GetModuleHandleW(null());
        let class = wide(CLASS_NAME);
        let cursor = LoadCursorW(
            null_mut(),
            windows_sys::Win32::UI::WindowsAndMessaging::IDC_ARROW,
        );
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: cursor,
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc) != 0
    });
    if ok {
        Ok(())
    } else {
        Err("no se pudo registrar la clase del diálogo".to_string())
    }
}

/// Shows a modal input dialog and returns the field values on accept.
pub fn input_dialog(owner: HWND, font: HFONT, spec: DialogSpec) -> Option<Vec<String>> {
    ensure_class().ok()?;
    let field_count = spec.fields.len();
    let client_width = 460i32;
    let mut field_tops = Vec::with_capacity(field_count);
    let mut y = 14i32;
    for _ in 0..field_count {
        field_tops.push(y);
        y += 52;
    }
    let button_y = y + 4;
    let client_height = button_y + 34 + 12;

    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_DLGMODALFRAME;
    let mut window_rect = RECT {
        left: 0,
        top: 0,
        right: client_width,
        bottom: client_height,
    };
    unsafe {
        AdjustWindowRectEx(&mut window_rect, style, 0, ex_style);
    }
    let window_width = window_rect.right - window_rect.left;
    let window_height = window_rect.bottom - window_rect.top;

    let mut x = 0i32;
    let mut cy = 0i32;
    if !owner.is_null() {
        let mut owner_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        unsafe {
            GetWindowRect(owner, &mut owner_rect);
            x = owner_rect.left + ((owner_rect.right - owner_rect.left) - window_width).max(0) / 2;
            cy = owner_rect.top + ((owner_rect.bottom - owner_rect.top) - window_height).max(0) / 2;
        }
    }

    let title = wide(&spec.title);
    let class = wide(CLASS_NAME);
    let hinstance = unsafe { GetModuleHandleW(null()) };
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            title.as_ptr(),
            style,
            x,
            cy,
            window_width,
            window_height,
            owner,
            null_mut(),
            hinstance,
            null_mut(),
        )
    };
    if hwnd.is_null() {
        return None;
    }

    let data = Box::new(DialogData {
        spec,
        controls: Vec::new(),
        done: false,
        result: None,
    });
    let data_ptr = Box::into_raw(data);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, data_ptr as isize);
    }

    let label_class = wide("STATIC");
    let edit_class = wide("EDIT");
    let combo_class = wide("COMBOBOX");
    let button_class = wide("BUTTON");
    let mut handles = Vec::with_capacity(field_count + 2);

    {
        let data_ref = unsafe { &mut *data_ptr };
        for (index, field) in data_ref.spec.fields.iter().enumerate() {
            let top = field_tops[index];
            let label = wide(&field.label);
            let label_hwnd = unsafe {
                CreateWindowExW(
                    0,
                    label_class.as_ptr(),
                    label.as_ptr(),
                    STYLE_LABEL,
                    18,
                    top,
                    client_width - 36,
                    18,
                    hwnd,
                    null_mut(),
                    hinstance,
                    null_mut(),
                )
            };
            if !label_hwnd.is_null() {
                unsafe {
                    SendMessageW(label_hwnd, WM_SETFONT, font as usize, 1);
                }
                handles.push(label_hwnd);
            }
            let control = match &field.kind {
                FieldKind::Text => {
                    let default = wide(&field.default);
                    let edit = unsafe {
                        CreateWindowExW(
                            WS_EX_CLIENTEDGE,
                            edit_class.as_ptr(),
                            default.as_ptr(),
                            STYLE_EDIT,
                            18,
                            top + 20,
                            client_width - 36,
                            24,
                            hwnd,
                            null_mut(),
                            hinstance,
                            null_mut(),
                        )
                    };
                    if !edit.is_null() {
                        unsafe {
                            SendMessageW(edit, WM_SETFONT, font as usize, 1);
                        }
                        handles.push(edit);
                    }
                    Created::Text(edit)
                }
                FieldKind::FileOpen { .. } | FieldKind::FileSave { .. } => {
                    let (save, title, filter, default_extension) = match &field.kind {
                        FieldKind::FileOpen { title, filter } => {
                            (false, title.clone(), filter.clone(), String::new())
                        }
                        FieldKind::FileSave {
                            title,
                            filter,
                            default_extension,
                        } => (
                            true,
                            title.clone(),
                            filter.clone(),
                            default_extension.clone(),
                        ),
                        _ => unreachable!(),
                    };
                    let default = wide(&field.default);
                    let edit_width = client_width - 36 - 48;
                    let edit = unsafe {
                        CreateWindowExW(
                            WS_EX_CLIENTEDGE,
                            edit_class.as_ptr(),
                            default.as_ptr(),
                            STYLE_EDIT,
                            18,
                            top + 20,
                            edit_width,
                            24,
                            hwnd,
                            null_mut(),
                            hinstance,
                            null_mut(),
                        )
                    };
                    if !edit.is_null() {
                        unsafe {
                            SendMessageW(edit, WM_SETFONT, font as usize, 1);
                        }
                        handles.push(edit);
                    }
                    let browse_text = wide("...");
                    let browse = unsafe {
                        CreateWindowExW(
                            0,
                            button_class.as_ptr(),
                            browse_text.as_ptr(),
                            STYLE_BUTTON,
                            18 + edit_width + 6,
                            top + 20,
                            38,
                            24,
                            hwnd,
                            (3000 + index) as _,
                            hinstance,
                            null_mut(),
                        )
                    };
                    if !browse.is_null() {
                        unsafe {
                            SendMessageW(browse, WM_SETFONT, font as usize, 1);
                        }
                    }
                    Created::File {
                        edit,
                        save,
                        title,
                        filter,
                        default_extension,
                    }
                }
                FieldKind::Combo(options) => {
                    let combo = unsafe {
                        CreateWindowExW(
                            0,
                            combo_class.as_ptr(),
                            null(),
                            STYLE_COMBO,
                            18,
                            top + 20,
                            client_width - 36,
                            200,
                            hwnd,
                            null_mut(),
                            hinstance,
                            null_mut(),
                        )
                    };
                    if !combo.is_null() {
                        unsafe {
                            SendMessageW(combo, WM_SETFONT, font as usize, 1);
                        }
                        for option in options {
                            let item = wide(&option.label);
                            unsafe {
                                SendMessageW(combo, CB_ADDSTRING, 0, item.as_ptr() as isize);
                            }
                        }
                        let selected = options
                            .iter()
                            .position(|option| {
                                option.value == field.default || option.label == field.default
                            })
                            .unwrap_or(0);
                        unsafe {
                            SendMessageW(combo, CB_SETCURSEL, selected, 0);
                        }
                        handles.push(combo);
                    }
                    Created::Combo(combo, options.clone())
                }
            };
            data_ref.controls.push(control);
        }

        let ok_text = wide(&data_ref.spec.ok);
        let cancel_text = wide(&data_ref.spec.cancel);
        let button_width = 110i32;
        let cancel_x = client_width - 18 - button_width;
        let ok_x = cancel_x - 10 - button_width;
        let cancel_btn = unsafe {
            CreateWindowExW(
                0,
                button_class.as_ptr(),
                cancel_text.as_ptr(),
                STYLE_BUTTON,
                cancel_x,
                button_y,
                button_width,
                28,
                hwnd,
                IDCANCEL as usize as _,
                hinstance,
                null_mut(),
            )
        };
        let ok_btn = unsafe {
            CreateWindowExW(
                0,
                button_class.as_ptr(),
                ok_text.as_ptr(),
                STYLE_BUTTON | windows_sys::Win32::UI::WindowsAndMessaging::BS_DEFPUSHBUTTON as u32,
                ok_x,
                button_y,
                button_width,
                28,
                hwnd,
                IDOK as usize as _,
                hinstance,
                null_mut(),
            )
        };
        for button in [cancel_btn, ok_btn] {
            if !button.is_null() {
                unsafe {
                    SendMessageW(button, WM_SETFONT, font as usize, 1);
                }
            }
        }
    }

    if !owner.is_null() {
        unsafe {
            EnableWindow(owner, 0);
        }
    }
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
        SetForegroundWindow(hwnd);
        if let Some(first) = handles.first() {
            SetFocus(*first);
        }
    }

    let mut msg = unsafe { std::mem::zeroed() };
    loop {
        let result = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if result <= 0 {
            if result == 0 {
                unsafe {
                    PostQuitMessage(msg.wParam as i32);
                }
            }
            break;
        }
        let handled = unsafe { IsDialogMessageW(hwnd, &msg) };
        if handled == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let done = unsafe { (*data_ptr).done };
        if done || unsafe { IsWindow(hwnd) } == 0 {
            break;
        }
    }
    if unsafe { IsWindow(hwnd) } != 0 {
        unsafe {
            DestroyWindow(hwnd);
        }
    }
    if !owner.is_null() {
        unsafe {
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
        }
    }
    let data = unsafe { Box::from_raw(data_ptr) };
    data.result
}

pub fn message_box(owner: HWND, text: &str, title: &str, flags: u32) -> i32 {
    let text = wide(text);
    let title = wide(title);
    unsafe { MessageBoxW(owner, text.as_ptr(), title.as_ptr(), flags) }
}

pub fn confirm(owner: HWND, text: &str, title: &str, danger: bool) -> bool {
    let flags = MB_YESNO | MB_ICONWARNING | if danger { MB_DEFBUTTON2 } else { 0 };
    message_box(owner, text, title, flags) == 6
}

pub fn error_box(owner: HWND, text: &str, title: &str) {
    message_box(owner, text, title, MB_OK | MB_ICONERROR);
}
