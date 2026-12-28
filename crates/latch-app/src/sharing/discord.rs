//! Discord, through the webhook of a channel. The user makes one in the browser or pastes its link; Discord lets no
//! other program list friends or write as the user (ARCHITECTURE s8).
//!
//! For tests, `LATCH_SHARE_URL` (`http://127.0.0.1:<port>/`) takes the place of `https://discord.com/`, and the
//! address of the sign-in goes to the file named by `LATCH_SHARE_SIGNIN` instead of the browser.

use std::env::VarError;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use super::signin::{Grant, SignIn, form};
use super::{Connected, Provider, Refusal};
use crate::http::{Address, Body, Failure, Request};

/// The application at Discord. Its rules keep the ID out of public source code, so it comes from the build.
const APPLICATION: Option<&str> = option_env!("LATCH_DISCORD_APP_ID");

/// As registered for the application, with /callback.
const PORTS: [u16; 3] = [47811, 47812, 47813];
const PATIENCE: Duration = Duration::from_secs(5 * 60);

/// How often a file is sent again when Discord wants a pause, and the longest pause in seconds.
const REPEATS: u32 = 3;
const LONGEST_PAUSE: u32 = 60;

/// The longest answer that is read.
const ANSWER: usize = 64 * 1024;

const NO_ANSWER: &str = "Discord did not answer. Check the internet connection and try again.";
const UNREAD: &str = "The file could not be read.";
const BUSY: &str = "Discord takes no more messages for a moment. Try again soon.";
const NOT_CONNECTED: &str = "Discord did not complete the connection. Try again.";

pub struct Discord;

impl Provider for Discord {
    fn id(&self) -> &'static str {
        "discord"
    }

    fn name(&self) -> &'static str {
        "Discord"
    }

    /// Discord takes 20 MiB from everyone, and more in boosted servers.
    fn limit(&self) -> u64 {
        20 << 20
    }

    fn can_connect(&self) -> bool {
        application().is_some()
    }

    fn connect(&self, cancelled: &AtomicBool) -> Result<Connected, String> {
        // Before anything else, so that a build without the ID has no way to a sign-in.
        let client =
            application().ok_or("Connecting is not available in this version of Latch.")?;
        let (base, test) = base()?;
        if test {
            let file =
                std::env::var_os("LATCH_SHARE_SIGNIN").ok_or("LATCH_SHARE_SIGNIN is not set.")?;
            let write = |address: &str| {
                std::fs::write(&file, address)
                    .map_err(|_| "The file for the sign-in could not be written.".to_owned())
            };
            return connect(&base, client, &PORTS, &write, cancelled);
        }
        let open = |address: &str| {
            crate::library::open(Path::new(address))
                .map_err(|_| "The browser could not be opened.".to_owned())
        };
        connect(&base, client, &PORTS, &open, cancelled)
    }

    fn from_link(&self, link: &str) -> Option<Connected> {
        Some(Connected {
            credential: parse(link)?,
            place: String::new(),
            name: "Discord".into(),
        })
    }

    fn send(
        &self,
        credential: &str,
        file: &Path,
        progress: &mut dyn FnMut(f32),
        cancelled: &AtomicBool,
    ) -> Result<(), Refusal> {
        let (base, _) = base().map_err(Refusal::Failed)?;
        send(&base, credential, file, progress, cancelled)
    }

    fn check(&self, credential: &str) -> Result<(), Refusal> {
        let (base, _) = base().map_err(Refusal::Failed)?;
        check(&base, credential)
    }

    fn delete(&self, credential: &str) -> Result<(), String> {
        delete(&base()?.0, credential)
    }
}

fn application() -> Option<&'static str> {
    APPLICATION.filter(|id| number(id))
}

/// Where Discord is, and whether it is the server of a test.
fn base() -> Result<(String, bool), String> {
    let local = |url: &str| {
        url.ends_with('/') && Address::parse(url).is_some_and(|address| !address.secure)
    };
    match std::env::var("LATCH_SHARE_URL") {
        Err(VarError::NotPresent) => Ok(("https://discord.com/".into(), false)),
        Ok(url) if local(&url) => Ok((url, true)),
        _ => Err("LATCH_SHARE_URL is not a local address.".into()),
    }
}

fn number(text: &str) -> bool {
    (1..=20).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_digit())
}

/// "<id>/<token>", with nothing that would change the address it becomes a part of.
fn credential(id: &str, token: &str) -> Option<String> {
    let valid = |c: u8| c.is_ascii_alphanumeric() || b"-_".contains(&c);
    let good = number(id) && !token.is_empty() && token.bytes().all(valid);
    good.then(|| format!("{id}/{token}"))
}

/// The credential in the link of a webhook.
fn parse(link: &str) -> Option<String> {
    let (host, path) = link.trim().strip_prefix("https://")?.split_once('/')?;
    let hosts = [
        "discord.com",
        "ptb.discord.com",
        "canary.discord.com",
        "discordapp.com",
    ];
    if !hosts.contains(&host) {
        return None;
    }
    let path = path.split(['?', '#']).next()?.trim_end_matches('/');
    let parts: Vec<&str> = path.split('/').collect();
    match parts[..] {
        ["api", "webhooks", id, token] | ["api", _, "webhooks", id, token] => credential(id, token),
        _ => None,
    }
}

fn webhook(base: &str, stored: &str) -> Option<String> {
    let (id, token) = stored.split_once('/')?;
    Some(format!("{base}api/v10/webhooks/{}", credential(id, token)?))
}

fn connect(
    base: &str,
    client: &str,
    ports: &[u16],
    open: &dyn Fn(&str) -> Result<(), String>,
    cancelled: &AtomicBool,
) -> Result<Connected, String> {
    let sign_in = SignIn {
        page: &format!("{base}oauth2/authorize"),
        client,
        scope: "webhook.incoming",
        ports,
        patience: PATIENCE,
    };
    exchange(base, client, sign_in.run(open, cancelled)?, cancelled)
}

/// Trades the code for the webhook that Discord made.
fn exchange(
    base: &str,
    client: &str,
    grant: Grant,
    cancelled: &AtomicBool,
) -> Result<Connected, String> {
    let text = form(&[
        ("grant_type", "authorization_code"),
        ("client_id", client),
        ("code", &grant.code),
        ("redirect_uri", &grant.redirect),
        ("code_verifier", &grant.verifier),
    ]);
    let body = Body {
        kind: "application/x-www-form-urlencoded",
        length: text.len() as u32,
        data: &mut Cursor::new(&text),
        progress: &mut |_| !cancelled.load(Ordering::Relaxed),
    };
    let request = Request::post(&format!("{base}api/v10/oauth2/token"), body);
    let request = request.map_err(|failure| match failure {
        Failure::Cancelled => "Connecting was cancelled.",
        _ => NO_ANSWER,
    })?;
    let answer = request.text(ANSWER).map_err(|_| NO_ANSWER)?;
    match request.status {
        200 => connected(&answer).ok_or_else(|| NOT_CONNECTED.into()),
        status => Err(not_exchanged(status, &answer)),
    }
}

/// The tokens for the account in the answer are not needed and not even taken out of it.
fn connected(answer: &[u8]) -> Option<Connected> {
    #[derive(Deserialize)]
    struct Answer {
        webhook: Webhook,
    }
    #[derive(Deserialize)]
    struct Webhook {
        id: String,
        token: String,
        channel_id: Option<String>,
        name: Option<String>,
    }
    let hook = serde_json::from_slice::<Answer>(answer).ok()?.webhook;
    let name = hook.name.unwrap_or_default();
    Some(Connected {
        credential: credential(&hook.id, &hook.token)?,
        place: hook.channel_id.unwrap_or_default(),
        name: match name.trim() {
            "" => "Discord".into(),
            name => name.into(),
        },
    })
}

fn not_exchanged(status: u32, answer: &[u8]) -> String {
    let answer: Value = serde_json::from_slice(answer).unwrap_or_default();
    match (status, answer["error"].as_str()) {
        (_, Some("invalid_grant")) => {
            "Discord no longer accepts this sign-in. Connect again.".into()
        }
        (_, Some("invalid_client" | "unauthorized_client")) => {
            "Discord does not accept this copy of Latch. Add a webhook link instead.".into()
        }
        (429, _) => "Discord takes no more sign-ins for a moment. Try again soon.".into(),
        _ => format!("Discord did not complete the connection (error {status}). Try again."),
    }
}

struct Answer {
    status: u32,
    /// Discord's own number for what is wrong, else 0.
    code: u64,
    /// The seconds to wait.
    pause: Option<u32>,
}

impl Answer {
    fn of(request: &Request) -> Self {
        let code = || {
            let text = request.text(ANSWER).ok()?;
            serde_json::from_slice::<Value>(&text).ok()?["code"].as_u64()
        };
        let good = (200..300).contains(&request.status);
        Self {
            status: request.status,
            code: if good { 0 } else { code().unwrap_or(0) },
            pause: request.retry_after(),
        }
    }

    fn result(&self) -> Result<(), Refusal> {
        match (self.status, self.code) {
            (200..300, _) => Ok(()),
            (413, _) | (_, 40005 | 50045) => Err(Refusal::TooLarge),
            // A 403 without a number of Discord comes from something in between.
            (401 | 404, _) | (403, 1..) => Err(Refusal::Gone),
            (429, _) => Err(Refusal::Failed(BUSY.into())),
            (status, _) => Err(Refusal::Failed(format!(
                "Discord answered with error {status}. Try again later."
            ))),
        }
    }
}

fn send(
    base: &str,
    credential: &str,
    file: &Path,
    progress: &mut dyn FnMut(f32),
    cancelled: &AtomicBool,
) -> Result<(), Refusal> {
    let url = webhook(base, credential).ok_or(Refusal::Gone)? + "?wait=true";
    let mut repeats = 0;
    loop {
        let answer = post(&url, file, progress, cancelled)?;
        let pause = answer.pause.unwrap_or(1);
        if answer.status != 429 || repeats == REPEATS || pause > LONGEST_PAUSE {
            return answer.result();
        }
        repeats += 1;
        let end = Instant::now() + Duration::from_secs(pause.into());
        while Instant::now() < end {
            if cancelled.load(Ordering::Relaxed) {
                return Err(Refusal::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Posts the file as a message, once.
fn post(
    url: &str,
    path: &Path,
    progress: &mut dyn FnMut(f32),
    cancelled: &AtomicBool,
) -> Result<Answer, Refusal> {
    let unread = |_| Refusal::Failed(UNREAD.into());
    let file = File::open(path).map_err(unread)?;
    let size = file.metadata().map_err(unread)?.len();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    let kind = match extension.to_str() {
        Some("mp4") => "video/mp4",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    };
    let random = || RandomState::new().hash_one(0);
    let boundary = format!("latch-{:016x}{:016x}", random(), random());
    // Windows allows no quotes or line ends in names.
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n\
         {{\"allowed_mentions\":{{\"parse\":[]}}}}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"{name}\"\r\nContent-Type: {kind}\r\n\r\n"
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let length = (head.len() + tail.len()) as u64 + size;
    let length = u32::try_from(length).map_err(|_| Refusal::TooLarge)?;
    let mut data = Cursor::new(head)
        .chain(file.take(size))
        .chain(Cursor::new(tail));
    let body = Body {
        kind: &format!("multipart/form-data; boundary={boundary}"),
        length,
        data: &mut data,
        progress: &mut |sent| {
            progress(sent as f32 / length as f32);
            !cancelled.load(Ordering::Relaxed)
        },
    };
    match Request::post(url, body) {
        Ok(request) => Ok(Answer::of(&request)),
        Err(Failure::Cancelled) => Err(Refusal::Cancelled),
        Err(Failure::File) => Err(Refusal::Failed(UNREAD.into())),
        Err(Failure::NoAnswer | Failure::Unreadable) => Err(Refusal::Failed(NO_ANSWER.into())),
    }
}

fn check(base: &str, credential: &str) -> Result<(), Refusal> {
    let url = webhook(base, credential).ok_or(Refusal::Gone)?;
    let request = Request::get(&url).map_err(|_| Refusal::Failed(NO_ANSWER.into()))?;
    Answer::of(&request).result()
}

fn delete(base: &str, credential: &str) -> Result<(), String> {
    let url = webhook(base, credential).ok_or("This webhook is not valid.")?;
    match Request::delete(&url).map_err(|_| NO_ANSWER)?.status {
        200..300 | 404 => Ok(()),
        429 => Err("Discord is busy. Try again soon.".into()),
        status => Err(format!(
            "Discord did not delete the webhook (error {status})."
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::thread::JoinHandle;

    use super::super::signin::tests::{asked, visit};
    use super::*;

    const HOOK: &str = "12/a-B_3";

    /// Says something only in a build without the ID, as others get it.
    #[test]
    fn without_an_id_nothing_connects() {
        if application().is_none() {
            assert!(!Discord.can_connect());
            let refused = Discord.connect(&AtomicBool::new(false)).err();
            assert!(refused.is_some_and(|why| why.contains("not available")));
        }
    }

    /// Answers one request after the other, each with a status (and headers) and a body, and gives what it got.
    fn serve(answers: &[(&'static str, &'static str)]) -> (String, JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let answers = answers.to_vec();
        let server = std::thread::spawn(move || {
            let answer = |(status, body): (&str, &str)| {
                let mut stream = listener.accept().unwrap().0;
                let (mut request, mut byte) = (Vec::new(), [0]);
                while !request.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let head = String::from_utf8(request.clone()).unwrap().to_lowercase();
                let length = head.split("content-length: ").nth(1);
                let length = length.map_or(0, |rest| {
                    rest.split("\r\n").next().unwrap().parse().unwrap()
                });
                let mut rest = (&stream).take(length);
                rest.read_to_end(&mut request).unwrap();
                let length = body.len();
                let text = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(text.as_bytes()).unwrap();
                request
            };
            answers.into_iter().map(answer).collect()
        });
        (format!("http://127.0.0.1:{port}/"), server)
    }

    fn file(name: &str, content: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("latch-{name}-{}.mp4", std::process::id()));
        std::fs::write(&path, content).unwrap();
        path
    }

    fn grant() -> Grant {
        Grant {
            code: "the/code".into(),
            redirect: "http://127.0.0.1:1/callback".into(),
            verifier: "the-verifier".into(),
        }
    }

    #[test]
    fn webhook_links_are_recognised() {
        for (text, found) in [
            ("https://discord.com/api/webhooks/12/a-B_3", Some(HOOK)),
            (
                " https://ptb.discord.com/api/webhooks/12/a-B_3/ ",
                Some(HOOK),
            ),
            (
                "https://discordapp.com/api/v10/webhooks/12/ab?wait=true",
                Some("12/ab"),
            ),
            ("http://discord.com/api/webhooks/12/ab", None),
            ("https://discord.com.example.com/api/webhooks/12/ab", None),
            ("https://example.com/api/webhooks/12/ab", None),
            ("https://discord.com@example.com/api/webhooks/12/ab", None),
            ("https://discord.com/api/webhooks/12", None),
            ("https://discord.com/api/webhooks/12a/ab", None),
            ("https://discord.com/api/webhooks/12/a%2Fb", None),
            ("https://discord.com/api/webhooks/12/ab/messages", None),
            ("https://discord.com/channels/@me/123", None),
            ("", None),
        ] {
            let link = Discord.from_link(text);
            let credential = link.as_ref().map(|link| link.credential.as_str());
            assert_eq!(credential, found, "{text}");
            assert!(link.is_none_or(|link| link.name == "Discord" && link.place.is_empty()));
        }
        assert_eq!(webhook("https://discord.com/", "12/../34"), None);
    }

    #[test]
    fn connecting_gives_the_webhook() {
        let answer = r#"{"access_token":"secret","webhook":{"id":"12","token":"a-B_3","channel_id":"77","name":" Clips "}}"#;
        let (base, server) = serve(&[("200 OK", answer)]);
        let start = format!("{base}oauth2/authorize?");
        let open = |address: &str| {
            assert!(address.starts_with(&start));
            assert_eq!(asked(address, "client_id"), "34");
            assert_eq!(asked(address, "scope"), "webhook.incoming");
            let query = format!("?code=the%2Fcode&state={}", asked(address, "state"));
            let redirect = asked(address, "redirect_uri");
            std::thread::spawn(move || visit(&redirect, &query));
            Ok(())
        };
        let made = connect(&base, "34", &[0], &open, &AtomicBool::new(false));
        let made = made.ok().unwrap();
        assert_eq!(made.credential, HOOK);
        assert_eq!((made.place.as_str(), made.name.as_str()), ("77", "Clips"));
        let request = String::from_utf8(server.join().unwrap().remove(0)).unwrap();
        assert!(request.starts_with("POST /api/v10/oauth2/token HTTP/1.1\r\n"));
        assert!(request.contains("Content-Type: application/x-www-form-urlencoded\r\n"));
        assert!(request.contains("grant_type=authorization_code&client_id=34&code=the%2Fcode&"));
        assert!(request.contains("&code_verifier=") && !request.contains("client_secret"));
    }

    #[test]
    fn a_failed_exchange_is_explained() {
        let go = AtomicBool::new(false);
        for (status, body, expected) in [
            (
                "400 Bad Request",
                r#"{"error":"invalid_grant","error_description":"private"}"#,
                "Connect again",
            ),
            (
                "401 Unauthorized",
                r#"{"error":"invalid_client"}"#,
                "this copy of Latch",
            ),
            ("429 Too Many Requests", "{}", "for a moment"),
            ("500 Internal Server Error", "private", "error 500"),
            ("200 OK", r#"{"access_token":"private"}"#, NOT_CONNECTED),
            (
                "200 OK",
                r#"{"webhook":{"id":"12","token":"private/../x"}}"#,
                NOT_CONNECTED,
            ),
        ] {
            let (base, server) = serve(&[(status, body)]);
            let error = exchange(&base, "34", grant(), &go).err().unwrap();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private") && !error.contains("the-verifier"));
            server.join().unwrap();
        }
    }

    #[test]
    fn a_missing_name_is_replaced() {
        let made = connected(br#"{"webhook":{"id":"12","token":"ab","name":null}}"#).unwrap();
        assert!(made.name == "Discord" && made.place.is_empty());
    }

    #[test]
    fn a_file_is_posted_as_it_is() {
        let content: Vec<u8> = (0..300_000u32).map(|n| (n * 7 % 251) as u8).collect();
        let path = file("post", &content);
        let (base, server) = serve(&[("200 OK", "{}")]);
        let mut last = 0.0;
        let go = AtomicBool::new(false);
        let sent = send(&base, HOOK, &path, &mut |share| last = share, &go);
        assert_eq!((sent, last), (Ok(()), 1.0));
        let request = server.join().unwrap().remove(0);
        let text = String::from_utf8_lossy(&request);
        assert!(text.starts_with("POST /api/v10/webhooks/12/a-B_3?wait=true HTTP/1.1\r\n"));
        assert!(text.contains("name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{\"allowed_mentions\":{\"parse\":[]}}\r\n--"));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(text.contains(&format!("name=\"files[0]\"; filename=\"{name}\"")));
        assert!(request.windows(content.len()).any(|part| part == content));

        let (base, _server) = serve(&[("200 OK", "{}")]);
        let stop = AtomicBool::new(true);
        let sent = send(&base, HOOK, &path, &mut |_| (), &stop);
        assert_eq!(sent, Err(Refusal::Cancelled));
        std::fs::remove_file(&path).unwrap();
        let sent = send(&base, HOOK, &path, &mut |_| (), &go);
        assert_eq!(sent, Err(Refusal::Failed(UNREAD.into())));
    }

    #[test]
    fn refusals_are_told_apart() {
        let path = file("refused", b"video");
        for (status, body, expected) in [
            (
                "413 Payload Too Large",
                r#"{"code":40005}"#,
                Refusal::TooLarge,
            ),
            ("413 Payload Too Large", "<html>", Refusal::TooLarge),
            ("400 Bad Request", r#"{"code":50045}"#, Refusal::TooLarge),
            ("404 Not Found", r#"{"code":10015}"#, Refusal::Gone),
            ("401 Unauthorized", "{}", Refusal::Gone),
            (
                "429 Too Many Requests\r\nRetry-After: 61",
                "{}",
                Refusal::Failed(BUSY.into()),
            ),
        ] {
            let (base, server) = serve(&[(status, body)]);
            let sent = send(&base, HOOK, &path, &mut |_| (), &AtomicBool::new(false));
            assert_eq!(sent, Err(expected), "{status}");
            server.join().unwrap();
        }
        let (base, server) = serve(&[("500 Internal Server Error", "")]);
        let sent = send(&base, HOOK, &path, &mut |_| (), &AtomicBool::new(false));
        assert!(matches!(sent, Err(Refusal::Failed(text)) if text.contains("500")));
        server.join().unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_pause_is_kept_and_the_file_sent_again() {
        let path = file("pause", b"video");
        let wait = |status: &'static str| (status, "{}");
        let (base, server) = serve(&[
            wait("429 Too Many Requests\r\nRetry-After: 1"),
            ("200 OK", "{}"),
        ]);
        let began = Instant::now();
        let go = AtomicBool::new(false);
        assert_eq!(send(&base, HOOK, &path, &mut |_| (), &go), Ok(()));
        assert!(began.elapsed() >= Duration::from_secs(1));
        let requests = server.join().unwrap();
        assert!(requests.len() == 2 && requests[1].windows(5).any(|part| part == b"video"));

        let (base, server) = serve(&[wait("429 Too Many Requests\r\nRetry-After: 0"); 4]);
        let sent = send(&base, HOOK, &path, &mut |_| (), &go);
        assert_eq!(sent, Err(Refusal::Failed(BUSY.into())));
        assert_eq!(server.join().unwrap().len(), 4);

        let (base, server) = serve(&[wait("429 Too Many Requests\r\nRetry-After: 60")]);
        let began = Instant::now();
        let sent = std::thread::scope(|scope| {
            scope.spawn(|| {
                server.join().unwrap();
                std::thread::sleep(Duration::from_millis(200));
                go.store(true, Ordering::Relaxed);
            });
            send(&base, HOOK, &path, &mut |_| (), &go)
        });
        assert_eq!(sent, Err(Refusal::Cancelled));
        assert!(began.elapsed() < Duration::from_secs(30));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_webhook_is_checked_and_deleted() {
        let (base, server) = serve(&[
            ("200 OK", "{}"),
            ("404 Not Found", "{}"),
            ("204 No Content", ""),
            ("404 Not Found", "{}"),
            ("403 Forbidden", "{}"),
        ]);
        assert_eq!(check(&base, HOOK), Ok(()));
        assert_eq!(check(&base, HOOK), Err(Refusal::Gone));
        assert_eq!(delete(&base, HOOK), Ok(()));
        assert_eq!(delete(&base, HOOK), Ok(()));
        assert!(delete(&base, HOOK).unwrap_err().contains("403"));
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with(b"GET /api/v10/webhooks/12/a-B_3 HTTP/1.1\r\n"));
        assert!(requests[2].starts_with(b"DELETE /api/v10/webhooks/12/a-B_3 HTTP/1.1\r\n"));
    }
}
