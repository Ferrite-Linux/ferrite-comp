//! Checking the user's password for the lock screen, through PAM
//! (service `ferrite-lock`, /etc/pam.d/ferrite-lock). As a normal user,
//! pam_unix checks our own password with its setuid helper.

use std::ffi::{CString, c_char, c_int, c_void};

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int,
    appdata_ptr: *mut c_void,
}

const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_REFRESH_CRED: c_int = 0x0010;

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conv: *const PamConv,
        pamh: *mut *mut c_void,
    ) -> c_int;
    fn pam_authenticate(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_setcred(pamh: *mut c_void, flags: c_int) -> c_int;
    fn pam_end(pamh: *mut c_void, status: c_int) -> c_int;
}

unsafe extern "C" {
    fn calloc(n: usize, size: usize) -> *mut c_void;
    fn strdup(s: *const c_char) -> *mut c_char;
}

/// Answers every prompt with the password (appdata), so PAM may ask once or twice.
extern "C" fn conversation(
    n: c_int,
    msgs: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    if n <= 0 || msgs.is_null() || resp.is_null() {
        return PAM_CONV_ERR;
    }
    // Safety: PAM passes `n` messages and frees the responses we allocate with malloc.
    unsafe {
        let out = calloc(n as usize, std::mem::size_of::<PamResponse>()) as *mut PamResponse;
        if out.is_null() {
            return PAM_BUF_ERR;
        }
        let password = appdata as *const c_char;
        for i in 0..n as usize {
            let m = *msgs.add(i);
            let style = if m.is_null() { 0 } else { (*m).msg_style };
            if style == PAM_PROMPT_ECHO_OFF || style == PAM_PROMPT_ECHO_ON {
                (*out.add(i)).resp = strdup(password);
            }
        }
        *resp = out;
    }
    PAM_SUCCESS
}

/// Is `password` right for `user`? Blocks (PAM may delay a failure).
pub fn authenticate(user: &str, password: &str) -> bool {
    let (Ok(service), Ok(user), Ok(pw)) = (
        CString::new("ferrite-lock"),
        CString::new(user),
        CString::new(password),
    ) else {
        return false;
    };
    let conv = PamConv {
        conv: conversation,
        appdata_ptr: pw.as_ptr() as *mut c_void,
    };
    let mut handle: *mut c_void = std::ptr::null_mut();
    // Safety: all pointers outlive the PAM transaction, which ends with pam_end.
    unsafe {
        if pam_start(service.as_ptr(), user.as_ptr(), &conv, &mut handle) != PAM_SUCCESS {
            return false;
        }
        let rc = pam_authenticate(handle, 0);
        if rc == PAM_SUCCESS {
            pam_setcred(handle, PAM_REFRESH_CRED);
        }
        pam_end(handle, rc);
        rc == PAM_SUCCESS
    }
}

/// The current user's login name and full name (GECOS).
pub fn current_user() -> (String, String) {
    let login = std::env::var("USER").unwrap_or_default();
    let full = std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|p| {
            p.lines().find_map(|l| {
                let f: Vec<&str> = l.split(':').collect();
                (f.first() == Some(&login.as_str()))
                    .then(|| {
                        f.get(4)
                            .map(|g| g.split(',').next().unwrap_or("").to_string())
                    })
                    .flatten()
            })
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| login.clone());
    (login, full)
}
