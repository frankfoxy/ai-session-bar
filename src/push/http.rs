use anyhow::{ensure, Context, Result};
use std::{ffi::c_void, ptr};
use windows::{core::{w, PCWSTR}, Win32::Networking::WinHttp::*};

struct Handle(*mut c_void);
impl Handle {
    fn checked(raw: *mut c_void) -> Result<Self> {
        ensure!(!raw.is_null(), "Could not open HTTPS connection");
        Ok(Self(raw))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { let _ = WinHttpCloseHandle(self.0); }
    }
}

pub(super) fn post(host: PCWSTR, path: &str, content_type: &str, body: &[u8]) -> Result<(u32, serde_json::Value)> {
    unsafe {
        let session = Handle::checked(WinHttpOpen(w!("CodexSessionBar/Push"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0))?;
        WinHttpSetTimeouts(session.0, 4000, 4000, 4000, 5000)?;
        let connection = Handle::checked(WinHttpConnect(session.0, host, 443, 0))?;
        let path: Vec<_> = path.encode_utf16().chain(Some(0)).collect();
        let request = Handle::checked(WinHttpOpenRequest(connection.0, w!("POST"), PCWSTR(path.as_ptr()),
            PCWSTR::null(), PCWSTR::null(), ptr::null(), WINHTTP_FLAG_SECURE))?;
        WinHttpSetOption(Some(request.0), WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes()))?;
        let headers: Vec<_> = format!("Content-Type: {content_type}\r\nAccept: application/json\r\n").encode_utf16().collect();
        let len = body.len().try_into()?;
        WinHttpSendRequest(request.0, Some(&headers), Some(body.as_ptr() as *const c_void), len, len, 0)?;
        WinHttpReceiveResponse(request.0, ptr::null_mut())?;
        let mut status = 0u32;
        let mut status_len = 4u32;
        WinHttpQueryHeaders(request.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(), Some((&mut status as *mut u32).cast()), &mut status_len, ptr::null_mut())?;
        if !(200..300).contains(&status) {
            return Ok((status, serde_json::Value::Null));
        }
        let mut buffer = [0u8; 2048];
        let mut data = Vec::new();
        loop {
            let mut count = 0;
            WinHttpReadData(request.0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut count)?;
            if count == 0 { break; }
            ensure!(data.len() + count as usize <= 16 * 1024, "Push response exceeds limit");
            data.extend_from_slice(&buffer[..count as usize]);
        }
        Ok((status, serde_json::from_slice(&data).context("Invalid push response")?))
    }
}
