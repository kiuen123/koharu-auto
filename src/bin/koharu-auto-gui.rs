#![windows_subsystem = "windows"]

#[cfg(windows)]
fn show_error_dialog(title: &str, message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, u_type: u32) -> i32;
    }

    const MB_ICONERROR: u32 = 0x10;
    let wide_title: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let wide_msg: Vec<u16> = OsStr::new(message).encode_wide().chain(Some(0)).collect();
    // SAFETY: both pointers reference null-terminated UTF-16 buffers valid for the call.
    unsafe {
        MessageBoxW(0, wide_msg.as_ptr(), wide_title.as_ptr(), MB_ICONERROR);
    }
}

#[cfg(not(windows))]
fn show_error_dialog(title: &str, message: &str) {
    eprintln!("{title}: {message}");
}

fn main() {
    if let Err(err) = koharu_auto::gui::run_gui() {
        show_error_dialog("Koharu Auto - Lỗi khởi động", &format!("{err:#}"));
    }
}
