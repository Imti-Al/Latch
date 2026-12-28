//! Signing in to a service in the browser: OAuth 2 with PKCE (RFC 7636, RFC 8252). The browser brings the answer
//! to a port of this computer that is open only while Latch waits.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, BCryptHash,
};

/// The longest request that is read. Browsers send the cookies of all local servers along.
const LARGEST: usize = 64 * 1024;
/// How long a client may take for its request.
const SLOWEST: Duration = Duration::from_secs(10);
/// The oldest client goes when there are more.
const CLIENTS: usize = 16;
const PAUSE: Duration = Duration::from_millis(50);

const PAGE: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Latch</title>\
<link rel=\"icon\" href=\"data:,\">\
<style>body{font:16px system-ui,sans-serif;background:#16181d;color:#e8eaed;display:grid;place-content:center;\
min-height:90vh;text-align:center}</style>\
<h1>Continue in Latch</h1><p>You can close this page.</p></html>";

/// What the service needs to be asked for.
pub struct SignIn<'a> {
    /// The address of the page, without a query.
    pub page: &'a str,
    pub client: &'a str,
    pub scope: &'a str,
    /// The first one that is free is used. The service has to know them.
    pub ports: &'a [u16],
    pub patience: Duration,
}

/// To be exchanged once for what the user allowed. All of it is secret but `redirect`.
pub struct Grant {
    pub code: String,
    pub redirect: String,
    pub verifier: String,
}

impl SignIn<'_> {
    /// Gives the address of the page to `open` and waits for the answer.
    pub fn run(
        &self,
        open: &dyn Fn(&str) -> Result<(), String>,
        cancelled: &AtomicBool,
    ) -> Result<Grant, String> {
        const NO_PORT: &str = "Another program uses the ports that Latch needs for the answer of the browser. Close it and try again.";
        const NO_RANDOM: &str = "Windows could not make a key for the sign-in.";
        let mut ports = self.ports.iter();
        let listener = ports
            .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).ok())
            .ok_or(NO_PORT)?;
        listener.set_nonblocking(true).map_err(|_| NO_PORT)?;
        let port = listener.local_addr().map_err(|_| NO_PORT)?.port();
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let state = random().ok_or(NO_RANDOM)?;
        let verifier = random().ok_or(NO_RANDOM)?;
        let query = form(&[
            ("response_type", "code"),
            ("client_id", self.client),
            ("scope", self.scope),
            ("redirect_uri", &redirect),
            ("state", &state),
            ("code_challenge", &challenge(&verifier).ok_or(NO_RANDOM)?),
            ("code_challenge_method", "S256"),
        ]);
        open(&format!("{}?{query}", self.page))?;
        let code = wait(&listener, &state, self.patience, cancelled)?;
        Ok(Grant {
            code,
            redirect,
            verifier,
        })
    }
}

/// Fields as in a query or a form.
pub fn form(fields: &[(&str, &str)]) -> String {
    let mut text = String::new();
    for (name, value) in fields {
        if !text.is_empty() {
            text.push('&');
        }
        text.push_str(name);
        text.push('=');
        for byte in value.bytes() {
            match byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                true => text.push(byte.into()),
                false => text.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    text
}

/// The first field of this name in a query.
fn field(query: &str, name: &str) -> Option<String> {
    let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    let mut bytes = pairs.find(|(key, _)| *key == name)?.1.bytes();
    let mut value = Vec::new();
    while let Some(byte) = bytes.next() {
        value.push(match byte {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            b'+' => b' ',
            byte => byte,
        });
    }
    String::from_utf8(value).ok()
}

/// 256 random bits, as 43 characters.
fn random() -> Option<String> {
    let mut bytes = [0; 32];
    let done = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    done.is_ok().then(|| base64url(&bytes))
}

fn challenge(verifier: &str) -> Option<String> {
    let mut hash = [0; 32];
    let text = verifier.as_bytes();
    let done = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, text, &mut hash) };
    done.is_ok().then(|| base64url(&hash))
}

/// Without padding.
fn base64url(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut text = String::new();
    for part in bytes.chunks(3) {
        let byte = |index: usize| u32::from(part.get(index).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for digit in 0..=part.len() {
            text.push(DIGITS[(bits >> (18 - 6 * digit) & 63) as usize].into());
        }
    }
    text
}

/// Takes the same time wherever the difference is.
fn same(one: &str, other: &str) -> bool {
    let pairs = one.bytes().zip(other.bytes());
    one.len() == other.len() && pairs.fold(0u8, |all, (a, b)| all | (a ^ b)) == 0
}

/// The code from the answer with this state. Everything else that arrives is refused, and nothing holds up the rest.
fn wait(
    listener: &TcpListener,
    state: &str,
    patience: Duration,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let end = Instant::now() + patience;
    let mut clients: Vec<Client> = Vec::new();
    while Instant::now() < end {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Connecting was cancelled.".into());
        }
        for _ in 0..CLIENTS {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            if clients.len() == CLIENTS {
                clients.remove(0);
            }
            clients.push(Client {
                stream,
                head: Vec::new(),
                since: Instant::now(),
            });
        }
        let mut found = None;
        clients.retain_mut(|client| {
            if found.is_some() {
                return true;
            }
            match client.read() {
                Reading::More => client.since.elapsed() < SLOWEST,
                Reading::Lost => false,
                Reading::Complete => {
                    found = callback(&client.head, state);
                    client.answer(found.is_some());
                    false
                }
            }
        });
        if let Some(answer) = found {
            return answer.map_err(|error| match error.as_str() {
                "access_denied" => "The connection was declined in the browser.".into(),
                _ => "The sign-in in the browser did not work. Try again.".into(),
            });
        }
        std::thread::sleep(PAUSE);
    }
    Err("The sign-in in the browser was not finished in time. Try again.".into())
}

/// The code or the error, if this is the request of the browser that was sent to the service.
fn callback(head: &[u8], state: &str) -> Option<Result<String, String>> {
    let line = head.split(|byte| *byte == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let (target, version) = line.strip_prefix("GET ")?.split_once(' ')?;
    let (path, query) = target.split_once('?')?;
    let ours = version.starts_with("HTTP/1.") && path == "/callback";
    if !ours || !same(&field(query, "state")?, state) {
        return None;
    }
    if let Some(error) = field(query, "error") {
        return Some(Err(error));
    }
    let code = field(query, "code")?;
    (1..=512).contains(&code.len()).then_some(Ok(code))
}

struct Client {
    stream: TcpStream,
    head: Vec<u8>,
    since: Instant,
}

enum Reading {
    More,
    Complete,
    Lost,
}

impl Client {
    /// Takes what has arrived, without waiting.
    fn read(&mut self) -> Reading {
        let mut buffer = [0; 4096];
        loop {
            match self.stream.read(&mut buffer) {
                Ok(0) => return Reading::Lost,
                Ok(count) => self.head.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Reading::More,
                Err(_) => return Reading::Lost,
            }
            if self.head.len() > LARGEST {
                return Reading::Lost;
            }
            if self.head.windows(4).any(|part| part == b"\r\n\r\n") {
                return Reading::Complete;
            }
        }
    }

    fn answer(&mut self, good: bool) {
        let (status, page) = match good {
            true => ("200 OK", PAGE),
            false => ("404 Not Found", ""),
        };
        let text = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'none'\r\n\
             Connection: close\r\n\r\n{page}",
            page.len()
        );
        // The answer fits into the buffer of a new connection, so this does not wait. The sign-in counts even
        // if the browser is gone by now.
        let _ = self.stream.write_all(text.as_bytes());
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
    }
}

#[cfg(test)]
pub mod tests {
    use std::cell::Cell;

    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    /// Asks as a browser does and gives the whole answer.
    pub fn visit(redirect: &str, query: &str) -> String {
        let (host, path) = redirect[7..].split_once('/').unwrap();
        let mut stream = TcpStream::connect(host).unwrap();
        let request = format!("GET /{path}{query} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    /// A field of the address that was opened.
    pub fn asked(address: &str, name: &str) -> String {
        field(address.split_once('?').unwrap().1, name).unwrap()
    }

    /// Signs in on any free port with `browser` in place of the browser.
    fn sign_in(
        patience: Duration,
        cancelled: &AtomicBool,
        browser: fn(String),
    ) -> Result<Grant, String> {
        let sign_in = SignIn {
            page: "https://example.com/authorize",
            client: "1",
            scope: "a b",
            ports: &[0],
            patience,
        };
        let running = Cell::new(None);
        let open = |address: &str| {
            let address = address.to_owned();
            running.set(Some(std::thread::spawn(move || browser(address))));
            Ok(())
        };
        let result = sign_in.run(&open, cancelled);
        running.take().unwrap().join().unwrap();
        result
    }

    #[test]
    fn the_challenge_is_that_of_the_standard() {
        // RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(challenge(verifier).as_deref(), Some(expected));
        assert_eq!(base64url(b"a"), "YQ");
        assert_eq!(base64url(b"ab"), "YWI");
        let (one, other) = (random().unwrap(), random().unwrap());
        assert!(one.len() == 43 && one != other);
    }

    #[test]
    fn fields_are_written_and_read() {
        let text = form(&[("a", "x y&z=/+%"), ("b", "-._~\u{e4}")]);
        assert_eq!(text, "a=x%20y%26z%3D%2F%2B%25&b=-._~%C3%A4");
        assert_eq!(field(&text, "a").as_deref(), Some("x y&z=/+%"));
        assert_eq!(field(&text, "b").as_deref(), Some("-._~\u{e4}"));
        assert_eq!(field("a=1+2", "a").as_deref(), Some("1 2"));
        for text in ["", "a", "a=%", "a=%4", "a=%zz", "a=%ff", "ab=1"] {
            assert_eq!(field(text, "a"), None, "{text}");
        }
    }

    #[test]
    fn only_the_right_request_is_the_answer() {
        let ask = |line: &str| callback(format!("{line}\r\nHost: a\r\n\r\n").as_bytes(), "right");
        assert_eq!(
            ask("GET /callback?code=c&state=right HTTP/1.1"),
            Some(Ok("c".into()))
        );
        assert_eq!(
            ask("GET /callback?error=access_denied&state=right HTTP/1.1"),
            Some(Err("access_denied".into()))
        );
        let long = format!(
            "GET /callback?state=right&code={} HTTP/1.1",
            "c".repeat(513)
        );
        for line in [
            "GET /callback?code=c&state=wrong HTTP/1.1",
            "GET /callback?code=c&state=righ HTTP/1.1",
            "GET /callback?code=c&state= HTTP/1.1",
            "GET /callback?code=c HTTP/1.1",
            "GET /callback?error=access_denied HTTP/1.1",
            "GET /callback?state=right HTTP/1.1",
            "GET /callback?code=&state=right HTTP/1.1",
            "GET /callback HTTP/1.1",
            "GET /callback/?code=c&state=right HTTP/1.1",
            "GET /other?code=c&state=right HTTP/1.1",
            "POST /callback?code=c&state=right HTTP/1.1",
            "GET /callback?code=c&state=right",
            &long,
            "",
        ] {
            assert_eq!(ask(line), None, "{line}");
        }
    }

    #[test]
    fn wrong_and_silent_clients_do_not_end_the_wait() {
        let began = Instant::now();
        let grant = sign_in(MINUTE, &AtomicBool::new(false), |address| {
            let (redirect, state) = (asked(&address, "redirect_uri"), asked(&address, "state"));
            let silent = TcpStream::connect(&redirect[7..redirect.len() - 9]).unwrap();
            let forged = visit(&redirect, "?code=forged&state=wrong");
            assert!(forged.starts_with("HTTP/1.1 404 ") && !forged.contains("forged"));
            let elsewhere = redirect.replace("callback", "other");
            let query = format!("?code=the%2Fcode&state={state}");
            assert!(visit(&elsewhere, &query).starts_with("HTTP/1.1 404 "));
            let answer = visit(&redirect, &query);
            assert!(answer.starts_with("HTTP/1.1 200 ") && answer.contains("Continue in Latch"));
            assert!(answer.contains("no-store") && answer.contains("no-referrer"));
            assert!(!answer.contains("the%2Fcode") && !answer.contains(&state));
            drop(silent);
        });
        let grant = grant.ok().unwrap();
        assert_eq!(grant.code, "the/code");
        assert!(grant.redirect.starts_with("http://127.0.0.1:"));
        assert!(began.elapsed() < SLOWEST);
    }

    #[test]
    fn the_address_asks_for_what_is_needed() {
        let cancelled = AtomicBool::new(false);
        let grant = sign_in(MINUTE, &cancelled, |address| {
            assert!(address.starts_with("https://example.com/authorize?response_type=code&"));
            assert_eq!(asked(&address, "client_id"), "1");
            assert_eq!(asked(&address, "scope"), "a b");
            assert_eq!(asked(&address, "code_challenge_method"), "S256");
            // The code is the challenge, for the comparison below.
            let (code, state) = (asked(&address, "code_challenge"), asked(&address, "state"));
            let redirect = asked(&address, "redirect_uri");
            visit(&redirect, &format!("?code={code}&state={state}"));
        });
        let grant = grant.ok().unwrap();
        assert_eq!(challenge(&grant.verifier), Some(grant.code));
    }

    #[test]
    fn declining_is_explained() {
        let error = sign_in(MINUTE, &AtomicBool::new(false), |address| {
            let query = format!("?error=access_denied&state={}", asked(&address, "state"));
            visit(&asked(&address, "redirect_uri"), &query);
        });
        assert!(error.err().unwrap().contains("declined"));
    }

    #[test]
    fn the_wait_ends_when_it_is_cancelled_or_too_long() {
        let began = Instant::now();
        let cancelled = AtomicBool::new(false);
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(PAUSE);
                cancelled.store(true, Ordering::Relaxed);
            });
            sign_in(MINUTE, &cancelled, |_| ()).err().unwrap()
        });
        assert!(error.contains("cancelled"));
        let error = sign_in(PAUSE, &AtomicBool::new(false), |_| ());
        assert!(error.err().unwrap().contains("in time"));
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn another_port_is_used_when_one_is_taken() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let sign_in = |ports: &[u16]| {
            let sign_in = SignIn {
                page: "https://example.com/authorize",
                client: "1",
                scope: "a",
                ports,
                patience: PAUSE,
            };
            let error = sign_in.run(&|_| Ok(()), &AtomicBool::new(false));
            error.err().unwrap()
        };
        assert!(sign_in(&[port]).contains("ports"));
        assert!(sign_in(&[port, 0]).contains("in time"));
    }
}
