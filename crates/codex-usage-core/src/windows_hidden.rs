use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::ExitStatusExt;
use std::process::{ExitStatus, Output};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::thread;

type Handle = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
const SW_HIDE: u16 = 0;
const INFINITE: u32 = 0xFFFF_FFFF;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const OPEN_EXISTING: u32 = 3;
const ERROR_BROKEN_PIPE: i32 = 109;

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: i32,
}

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: u32,
    dw_y: u32,
    dw_x_size: u32,
    dw_y_size: u32,
    dw_x_count_chars: u32,
    dw_y_count_chars: u32,
    dw_fill_attribute: u32,
    dw_flags: u32,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: Handle,
    h_std_output: Handle,
    h_std_error: Handle,
}

#[repr(C)]
struct ProcessInformation {
    h_process: Handle,
    h_thread: Handle,
    dw_process_id: u32,
    dw_thread_id: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h_object: Handle) -> i32;
    fn CreatePipe(
        h_read_pipe: *mut Handle,
        h_write_pipe: *mut Handle,
        lp_pipe_attributes: *const SecurityAttributes,
        n_size: u32,
    ) -> i32;
    fn SetHandleInformation(h_object: Handle, dw_mask: u32, dw_flags: u32) -> i32;
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const SecurityAttributes,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: Handle,
    ) -> Handle;
    fn CreateProcessW(
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *const SecurityAttributes,
        lp_thread_attributes: *const SecurityAttributes,
        b_inherit_handles: i32,
        dw_creation_flags: u32,
        lp_environment: *const c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const StartupInfoW,
        lp_process_information: *mut ProcessInformation,
    ) -> i32;
    fn ReadFile(
        h_file: Handle,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut u32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateDesktopW(
        lpsz_desktop: *const u16,
        lpsz_device: *const u16,
        p_devmode: *const c_void,
        dw_flags: u32,
        dw_desired_access: u32,
        lpsa: *const SecurityAttributes,
    ) -> Handle;
}

struct OwnedHandle(Handle);

unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn to_wide_nul(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn ensure_hidden_desktop() -> io::Result<Vec<u16>> {
    static HIDDEN_DESKTOP: OnceLock<Option<usize>> = OnceLock::new();
    let name = to_wide_nul(OsStr::new("codex_tray_hidden"));
    let handle = HIDDEN_DESKTOP.get_or_init(|| {
        let h = unsafe { CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null()) };
        if h.is_null() { None } else { Some(h as usize) }
    });
    if handle.is_some() {
        Ok(name)
    } else {
        Err(io::Error::other("failed to create hidden desktop"))
    }
}

fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn build_command_line(program: &OsStr, args: &[&str]) -> Vec<u16> {
    let mut cmd = quote_windows_arg(&program.to_string_lossy());
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_arg(arg));
    }
    to_wide_nul(OsStr::new(&cmd))
}

/// Builds a Unicode environment block with the current environment plus `extra`
/// (overriding same-named variables, case-insensitively), sorted as Windows expects.
fn build_environment_block(extra: &[(&str, &str)]) -> Vec<u16> {
    let mut vars: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .map(|(key, value)| (key.to_string_lossy().to_uppercase(), (key, value)))
        .collect();
    for (key, value) in extra {
        vars.insert(
            key.to_uppercase(),
            (OsString::from(key), OsString::from(value)),
        );
    }
    let mut block = Vec::new();
    for (key, value) in vars.values() {
        block.extend(key.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn create_inheritable_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as u32,
        lp_security_descriptor: null_mut(),
        b_inherit_handle: 1,
    };
    let mut read_h = null_mut();
    let mut write_h = null_mut();
    let ok = unsafe { CreatePipe(&mut read_h, &mut write_h, &sa, 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let read = OwnedHandle(read_h);
    let write = OwnedHandle(write_h);
    if unsafe { SetHandleInformation(read.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((read, write))
}

fn read_all(handle: OwnedHandle) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let mut read_bytes = 0u32;
        let ok = unsafe {
            ReadFile(
                handle.0,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read_bytes,
                null_mut(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_BROKEN_PIPE) || read_bytes == 0 {
                break;
            }
            break;
        }
        if read_bytes == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read_bytes as usize]);
    }
    out
}

/// Runs a CLI command on a hidden Win32 desktop so neither the process nor any
/// descendant (e.g. `agy.exe` spawning a child hub/console) can flash a window.
/// `env` is added to the inherited environment of the child.
pub(crate) fn run_hidden_output(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &str)],
) -> io::Result<Output> {
    let mut desktop_name = ensure_hidden_desktop()?;
    let (out_read, out_write) = create_inheritable_pipe()?;
    let (err_read, err_write) = create_inheritable_pipe()?;

    let sa = SecurityAttributes {
        n_length: std::mem::size_of::<SecurityAttributes>() as u32,
        lp_security_descriptor: null_mut(),
        b_inherit_handle: 1,
    };
    let nul_name = to_wide_nul(OsStr::new("NUL"));
    let nul_h = unsafe {
        CreateFileW(
            nul_name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if nul_h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let nul_in = OwnedHandle(nul_h);

    let mut cmdline = build_command_line(program, args);
    let env_block = (!env.is_empty()).then(|| build_environment_block(env));
    let (env_ptr, env_flag) = match &env_block {
        Some(block) => (block.as_ptr() as *const c_void, CREATE_UNICODE_ENVIRONMENT),
        None => (null(), 0),
    };
    let si = StartupInfoW {
        cb: std::mem::size_of::<StartupInfoW>() as u32,
        lp_reserved: null_mut(),
        lp_desktop: desktop_name.as_mut_ptr(),
        lp_title: null_mut(),
        dw_x: 0,
        dw_y: 0,
        dw_x_size: 0,
        dw_y_size: 0,
        dw_x_count_chars: 0,
        dw_y_count_chars: 0,
        dw_fill_attribute: 0,
        dw_flags: STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW,
        w_show_window: SW_HIDE,
        cb_reserved2: 0,
        lp_reserved2: null_mut(),
        h_std_input: nul_in.0,
        h_std_output: out_write.0,
        h_std_error: err_write.0,
    };
    let mut pi = ProcessInformation {
        h_process: null_mut(),
        h_thread: null_mut(),
        dw_process_id: 0,
        dw_thread_id: 0,
    };

    let created = unsafe {
        CreateProcessW(
            null(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | env_flag,
            env_ptr,
            null(),
            &si,
            &mut pi,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }

    let process = OwnedHandle(pi.h_process);
    let _thread = OwnedHandle(pi.h_thread);

    // Close write ends in the parent so read loops see EOF when child exits.
    drop(out_write);
    drop(err_write);
    drop(nul_in);

    let stderr_thread = thread::spawn(move || read_all(err_read));
    let stdout = read_all(out_read);
    let stderr = stderr_thread.join().unwrap_or_default();

    unsafe {
        WaitForSingleObject(process.0, INFINITE);
    }
    let mut exit_code = 1u32;
    unsafe {
        GetExitCodeProcess(process.0, &mut exit_code);
    }

    Ok(Output {
        status: ExitStatus::from_raw(exit_code),
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_windows_arguments_safely() {
        assert_eq!(quote_windows_arg("agy"), "agy");
        assert_eq!(quote_windows_arg("/usage"), "/usage");
        assert_eq!(quote_windows_arg("a b"), "\"a b\"");
        assert_eq!(quote_windows_arg("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn runs_cmd_on_hidden_desktop_and_captures_stdout() {
        let output = run_hidden_output(OsStr::new("cmd.exe"), &["/C", "echo", "ok"], &[])
            .expect("hidden process should run");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }

    #[test]
    fn passes_extra_environment_to_hidden_process() {
        let output = run_hidden_output(
            OsStr::new("cmd.exe"),
            &["/C", "echo", "%CODEX_TRAY_TEST_ENV%"],
            &[("CODEX_TRAY_TEST_ENV", "from-env")],
        )
        .expect("hidden process should run");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "from-env");
    }
}
