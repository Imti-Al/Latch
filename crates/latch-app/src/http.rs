//! Requests over HTTPS, for updates and for sending clips. They block, so they run on threads of their own.

use std::ffi::c_void;
use std::io::Read;

use windows::Win32::Networking::WinHttp::*;
use windows::core::{HSTRING, PCWSTR, w};

/// Why there is no answer to use.
#[derive(Debug, PartialEq)]
pub enum Failure {
    NoAnswer,
    /// The address is not valid, or the answer is longer than expected.
    Unreadable,
    /// What should be sent could not be read.
    File,
    Cancelled,
}

/// `https://host/path`, or `http://127.0.0.1:port/path` for tests.
#[derive(Debug, PartialEq)]
pub struct Address<'a> {
    pub secure: bool,
    host: &'a str,
    pub port: u16,
    path: &'a str,
}

impl<'a> Address<'a> {
    pub fn parse(url: &'a str) -> Option<Self> {
        if !url.bytes().all(|c| c.is_ascii_graphic() && c != b'\\') {
            return None;
        }
        let (secure, rest) = match url.strip_prefix("https://") {
            Some(rest) => (true, rest),
            None => (false, url.strip_prefix("http://127.0.0.1:")?),
        };
        let (front, path) = rest.split_at(rest.find('/')?);
        let digits = |text: &str| text.bytes().all(|c| c.is_ascii_digit());
        let (host, port) = match secure {
            true => (front, 443),
            false => ("127.0.0.1", front.parse().ok().filter(|_| digits(front))?),
        };
        let valid = |c: u8| c.is_ascii_alphanumeric() || b"-.".contains(&c);
        (port != 0 && !host.is_empty() && host.bytes().all(valid)).then_some(Self {
            secure,
            host,
            port,
            path,
        })
    }
}

struct Handle(*mut c_void);

impl Handle {
    fn new(handle: *mut c_void) -> Result<Self, Failure> {
        match handle.is_null() {
            true => Err(Failure::NoAnswer),
            false => Ok(Self(handle)),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// What a request sends.
pub struct Body<'a> {
    /// The `Content-Type`.
    pub kind: &'a str,
    pub length: u32,
    pub data: &'a mut dyn Read,
    /// Gets the bytes sent so far; false cancels.
    pub progress: &'a mut dyn FnMut(u64) -> bool,
}

/// A request whose answer has begun. The fields close in this order.
pub struct Request {
    request: Handle,
    _connection: Handle,
    _session: Handle,
    pub status: u32,
}

impl Request {
    pub fn get(url: &str) -> Result<Self, Failure> {
        Self::start(w!("GET"), url, None)
    }

    pub fn post(url: &str, body: Body) -> Result<Self, Failure> {
        Self::start(w!("POST"), url, Some(body))
    }

    pub fn delete(url: &str) -> Result<Self, Failure> {
        Self::start(w!("DELETE"), url, None)
    }

    fn start(verb: PCWSTR, url: &str, body: Option<Body>) -> Result<Self, Failure> {
        let address = Address::parse(url).ok_or(Failure::Unreadable)?;
        let (proxy, flags) = match address.secure {
            true => (WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE),
            false => (WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_OPEN_REQUEST_FLAGS(0)),
        };
        // What is sent or deleted concerns this address and no other.
        let get = unsafe { verb.as_wide() == w!("GET").as_wide() };
        let redirects = match address.secure && get {
            true => WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
            false => WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        };
        // A slow connection needs longer for a piece, and the server for its answer to a large file.
        let patience = if body.is_some() { 60_000 } else { 15_000 };
        let none = PCWSTR::null();
        let lost = |_| Failure::NoAnswer;
        unsafe {
            let session = Handle::new(WinHttpOpen(w!("Latch"), proxy, none, none, 0))?;
            WinHttpSetTimeouts(session.0, 10_000, 10_000, patience, patience).map_err(lost)?;
            let host = HSTRING::from(address.host);
            let connection = Handle::new(WinHttpConnect(session.0, &host, address.port, 0))?;
            let request = Handle::new(WinHttpOpenRequest(
                connection.0,
                verb,
                &HSTRING::from(address.path),
                none,
                none,
                std::ptr::null(),
                flags,
            ))?;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&redirects.to_ne_bytes()),
            )
            .map_err(lost)?;
            match body {
                None => {
                    WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(lost)?;
                }
                Some(body) => {
                    let head: Vec<u16> = format!("Content-Type: {}", body.kind)
                        .encode_utf16()
                        .collect();
                    WinHttpSendRequest(request.0, Some(&head), None, 0, body.length, 0)
                        .map_err(lost)?;
                    send(&request, body)?;
                }
            }
            WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(lost)?;
            let status = number(&request, WINHTTP_QUERY_STATUS_CODE).ok_or(Failure::NoAnswer)?;
            Ok(Self {
                request,
                _connection: connection,
                _session: session,
                status,
            })
        }
    }

    /// After how many seconds the server wants to be asked again.
    pub fn retry_after(&self) -> Option<u32> {
        // By its name, as text: WinHTTP does not find this one by its number.
        let mut text = [0u16; 32];
        let mut size = size_of_val(&text) as u32;
        unsafe {
            WinHttpQueryHeaders(
                self.request.0,
                WINHTTP_QUERY_CUSTOM,
                w!("Retry-After"),
                Some(text.as_mut_ptr().cast()),
                &mut size,
                std::ptr::null_mut(),
            )
        }
        .ok()?;
        let text = String::from_utf16(&text[..size as usize / 2]).ok()?;
        // Discord may give parts of a second.
        let seconds: f32 = text.trim().parse().ok()?;
        (seconds >= 0.0).then(|| seconds.ceil() as u32)
    }

    /// The next bytes of the answer, 0 at its end.
    pub fn read(&self, buffer: &mut [u8]) -> Option<usize> {
        let mut count = 0;
        unsafe {
            WinHttpReadData(
                self.request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut count,
            )
        }
        .ok()?;
        Some(count as usize)
    }

    /// The whole answer, if it has at most `limit` bytes.
    pub fn text(&self, limit: usize) -> Result<Vec<u8>, Failure> {
        let mut text = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match self.read(&mut buffer).ok_or(Failure::NoAnswer)? {
                0 => return Ok(text),
                count => text.extend_from_slice(&buffer[..count]),
            }
            if text.len() > limit {
                return Err(Failure::Unreadable);
            }
        }
    }
}

/// A header of the answer that is a number.
fn number(request: &Handle, header: u32) -> Option<u32> {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            header | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut value).cast()),
            &mut size,
            std::ptr::null_mut(),
        )
    }
    .ok()?;
    Some(value)
}

fn send(request: &Handle, body: Body) -> Result<(), Failure> {
    let mut buffer = vec![0; 64 * 1024];
    let mut sent = 0;
    // shortcut: a connection that stalls delays cancelling by up to the timeout, use asynchronous requests
    // if it has to be immediate.
    while (body.progress)(sent) {
        if sent == u64::from(body.length) {
            return Ok(());
        }
        let count = body.data.read(&mut buffer).map_err(|_| Failure::File)?;
        if count == 0 || sent + count as u64 > u64::from(body.length) {
            return Err(Failure::File);
        }
        let mut rest = &buffer[..count];
        while !rest.is_empty() {
            let (mut written, data) = (0, rest.as_ptr().cast());
            let done =
                unsafe { WinHttpWriteData(request.0, Some(data), rest.len() as u32, &mut written) };
            if done.is_err() || written == 0 {
                // A server that refuses the file may answer before it has all of it.
                return Ok(());
            }
            rest = &rest[written as usize..];
        }
        sent += count as u64;
    }
    Err(Failure::Cancelled)
}
