//! Sharing files from the library and the export panel: copied for pasting into any chat, or to Discord
//! (ARCHITECTURE s8). Discord lets no other program list friends or write as the user, so a friend is a link to
//! the chat, which is opened with the files on the clipboard, and only a channel with a webhook gets them directly.
//!
//! For tests, `LATCH_SHARE_URL` (`http://127.0.0.1:<port>/`) takes the place of `https://discord.com/`.

use std::cell::RefCell;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Cursor, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use slint::ComponentHandle;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::UI::Shell::{ASSOCF_IS_PROTOCOL, ASSOCSTR_COMMAND, AssocQueryStringW};
use windows::core::{PCWSTR, w};

use crate::http::{Address, Body, Failure, Request};
use crate::{App, Editor, Library, ShareRow, clipboard, editor, library, model, plan, shell};

/// In MB. Discord takes 20 MiB from everyone (raised from 10 in September 2026).
const LIMIT: &str = "20";

/// The same in bytes, 20 MiB.
const DISCORD_LIMIT: u64 = 20 << 20;

const NO_ANSWER: &str = "Discord did not answer. Check the internet connection and try again.";

/// A friend, group or channel. The file is `share.json`; the one used last comes first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Contact {
    name: String,
    link: Link,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Link {
    /// "@me/<channel>" or "<server>/<channel>".
    Chat(String),
    /// "<id>/<token>". Whoever has it can post there, so the file has it encrypted for this Windows user.
    Webhook(#[serde(with = "secret")] String),
}

#[derive(Debug, PartialEq, Serialize)]
struct Book {
    /// The largest size of an MP4 made for sharing, in MB as typed.
    limit: String,
    contacts: Vec<Contact>,
    /// Contacts that cannot be read, such as those of another Windows user. They stay in the file.
    #[serde(skip)]
    unread: Vec<Value>,
    /// The file could not be read, so it is not replaced.
    #[serde(skip)]
    broken: bool,
}

impl Default for Book {
    fn default() -> Self {
        Self {
            limit: LIMIT.into(),
            contacts: Vec::new(),
            unread: Vec::new(),
            broken: false,
        }
    }
}

/// Length and time of the last change.
type Stamp = Option<(u64, SystemTime)>;

/// An MP4 that was made of a recording for sharing, to be used again.
#[derive(Clone, PartialEq)]
struct Source {
    path: PathBuf,
    modified: Option<SystemTime>,
    limit: Option<u64>,
}

#[derive(Default)]
struct Sharing {
    /// What the dialog is about.
    files: Vec<PathBuf>,
    book: Book,
    /// With what the MP4 was like, as its name may belong to another file by now.
    made: Vec<(Source, PathBuf, Stamp)>,
}

thread_local! {
    static SHARING: RefCell<Sharing> = RefCell::default();
}

impl Link {
    fn parse(text: &str) -> Option<Self> {
        let rest = text.trim().strip_prefix("https://")?;
        let (host, path) = rest.split_once('/')?;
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
        let id =
            |text: &str| (1..=20).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_digit());
        let token = |text: &str| {
            let valid = |c: u8| c.is_ascii_alphanumeric() || b"-_".contains(&c);
            !text.is_empty() && text.bytes().all(valid)
        };
        match parts[..] {
            // The link of a message has its number at the end.
            ["channels", server, channel] | ["channels", server, channel, _]
                if (server == "@me" || id(server)) && id(channel) =>
            {
                Some(Self::Chat(format!("{server}/{channel}")))
            }
            ["api", "webhooks", hook, key] | ["api", _, "webhooks", hook, key]
                if id(hook) && token(key) =>
            {
                Some(Self::Webhook(format!("{hook}/{key}")))
            }
            _ => None,
        }
    }
}

/// Encrypted by Windows for this user, as hex.
mod secret {
    use serde::{Deserialize, Deserializer, Serializer, de, ser};

    pub fn serialize<S: Serializer>(text: &str, to: S) -> Result<S::Ok, S::Error> {
        let data = super::protect(text.as_bytes(), true);
        let data = data.ok_or_else(|| ser::Error::custom("Windows could not encrypt the link"))?;
        let hex: String = data.iter().map(|byte| format!("{byte:02x}")).collect();
        to.serialize_str(&hex)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<String, D::Error> {
        let hex = String::deserialize(from)?;
        let bytes = hex.as_bytes().chunks(2);
        let data: Option<Vec<u8>> = bytes
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect();
        data.and_then(|data| super::protect(&data, false))
            .and_then(|text| String::from_utf8(text).ok())
            .ok_or_else(|| de::Error::custom("the link is not readable for this user"))
    }
}

/// Encrypts (`on`) or decrypts.
fn protect(data: &[u8], on: bool) -> Option<Vec<u8>> {
    let from = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut to = CRYPT_INTEGER_BLOB::default();
    let flags = CRYPTPROTECT_UI_FORBIDDEN;
    unsafe {
        match on {
            true => CryptProtectData(&from, PCWSTR::null(), None, None, None, flags, &mut to),
            false => CryptUnprotectData(&from, None, None, None, None, flags, &mut to),
        }
        .ok()?;
        let made = std::slice::from_raw_parts(to.pbData, to.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(to.pbData.cast())));
        Some(made)
    }
}

fn file() -> PathBuf {
    latch_shared::data_directory().join("share.json")
}

impl Book {
    fn load() -> Self {
        match std::fs::read(file()) {
            Ok(text) => Self::read(&text),
            Err(error) => Self {
                broken: error.kind() != ErrorKind::NotFound,
                ..Self::default()
            },
        }
    }

    fn read(text: &[u8]) -> Self {
        let mut book = Self::default();
        let Ok(Value::Object(value)) = serde_json::from_slice(text) else {
            book.broken = true;
            return book;
        };
        if let Some(limit) = value.get("limit").and_then(Value::as_str) {
            book.limit = limit.into();
        }
        let contacts = value.get("contacts").and_then(Value::as_array);
        for contact in contacts.into_iter().flatten() {
            match Contact::deserialize(contact) {
                Ok(contact) => book.contacts.push(contact),
                Err(_) => book.unread.push(contact.clone()),
            }
        }
        book
    }

    fn write(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(contacts) = value["contacts"].as_array_mut() {
            contacts.extend(self.unread.iter().cloned());
        }
        serde_json::to_vec_pretty(&value)
    }

    fn save(&self) -> Result<(), String> {
        if self.broken {
            return Err(
                "The list of contacts (share.json) could not be read, so it was not changed."
                    .into(),
            );
        }
        let new = file().with_extension("json.new");
        let text = self.write().map_err(|error| error.to_string())?;
        std::fs::create_dir_all(latch_shared::data_directory())
            .and_then(|()| std::fs::write(&new, text))
            .and_then(|()| std::fs::rename(&new, file()))
            .map_err(|error| format!("The list could not be saved: {error}"))
    }

    fn add(&mut self, name: &str, link: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter a name.".into());
        }
        let link =
            Link::parse(link).ok_or("This is not a link to a Discord chat, channel or webhook.")?;
        let same = |other: &Contact| other.name.eq_ignore_ascii_case(name);
        if self.contacts.iter().any(same) {
            return Err(format!("{name} is in the list already."));
        }
        let name = name.into();
        self.contacts.insert(0, Contact { name, link });
        Ok(())
    }
}

fn stamp(path: &Path) -> Stamp {
    let file = path.metadata().ok()?;
    Some((file.len(), file.modified().ok()?))
}

/// Only recordings: an MP4 was exported the way the user wants it, and a screenshot is small.
fn needs_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
}

fn count(files: usize) -> String {
    match files {
        1 => "the file".into(),
        files => format!("{files} files"),
    }
}

/// Names Discord's limit if a file that goes as it is has more.
fn too_large(files: &[PathBuf]) -> String {
    let size = |file: &PathBuf| file.metadata().map_or(0, |file| file.len());
    let sizes = files.iter().filter(|file| !needs_mp4(file)).map(size);
    let sizes: Vec<u64> = sizes.filter(|size| *size > DISCORD_LIMIT).collect();
    let what = match (&sizes[..], files.len()) {
        ([], _) => return String::new(),
        ([size], 1) => format!("This file has {}.", plan::megabytes(*size)),
        ([_], _) => "One file has more than 20 MB.".into(),
        (sizes, _) => format!("{} files have more than 20 MB.", sizes.len()),
    };
    format!("{what} Without Nitro, Discord takes at most 20 MB per file.")
}

/// Opens the dialog for these files.
pub fn ask(ui: &App, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    let view = ui.global::<Library>();
    let title = match &files[..] {
        [file] => file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into(),
        files => count(files.len()),
    };
    view.set_share_title(format!("Share {title}").into());
    view.set_share_converts(files.iter().any(|file| needs_mp4(file)));
    view.set_share_warning(too_large(&files).into());
    view.set_share_adding(false);
    view.set_problem("".into());
    SHARING.with_borrow_mut(|sharing| {
        (sharing.files, sharing.book) = (files, Book::load());
        view.set_share_limit(sharing.book.limit.as_str().into());
        show_contacts(&view, &sharing.book);
    });
    view.set_dialog(4);
}

fn show_contacts(view: &Library, book: &Book) {
    let rows = book.contacts.iter().map(|contact| ShareRow {
        name: contact.name.as_str().into(),
        direct: matches!(contact.link, Link::Webhook(_)),
    });
    view.set_share_rows(model(rows.collect()));
}

/// Changes the list and shows it, or what is wrong.
fn change(ui: &App, change: impl FnOnce(&mut Book) -> Result<(), String>) {
    let view = ui.global::<Library>();
    let done = SHARING.with_borrow_mut(|sharing| {
        let done = change(&mut sharing.book).and_then(|()| sharing.book.save());
        show_contacts(&view, &sharing.book);
        done
    });
    match done {
        Ok(()) => {
            view.set_problem("".into());
            view.set_share_adding(false);
        }
        Err(error) => view.set_problem(error.into()),
    }
}

/// Copies the files, or sends them to the contact at this place. Recordings become MP4s first.
fn share(ui: &App, contact: i32, limit: &str) -> Result<(), String> {
    let (files, contact) = SHARING.with_borrow(|sharing| {
        let contact = usize::try_from(contact).ok();
        let contact = contact.and_then(|contact| sharing.book.contacts.get(contact));
        (sharing.files.clone(), contact.cloned())
    });
    if files.iter().any(|file| !file.exists()) {
        return Err("The file no longer exists.".into());
    }
    let size = plan::limit(limit)?;
    let sources: Vec<Option<Source>> = files
        .iter()
        .map(|path| {
            needs_mp4(path).then(|| Source {
                path: path.clone(),
                modified: path.metadata().and_then(|file| file.modified()).ok(),
                limit: size,
            })
        })
        .collect();
    let mut ready = files;
    let mut missing = Vec::new();
    SHARING.with_borrow(|sharing| {
        for (index, source) in sources.into_iter().enumerate() {
            let Some(source) = source else { continue };
            let made = sharing.made.iter().find(|(other, made, before)| {
                *other == source && before.is_some() && stamp(made) == *before
            });
            match made {
                Some((_, made, _)) => ready[index] = made.clone(),
                None => missing.push((index, source)),
            }
        }
    });
    let direct = matches!(&contact, Some(contact) if matches!(contact.link, Link::Webhook(_)));
    if (direct || !missing.is_empty()) && ui.global::<Editor>().get_saving() {
        return Err("Wait until the other file is saved or sent.".into());
    }
    SHARING.with_borrow_mut(|sharing| {
        sharing.book.limit = limit.trim().into();
        if let Some(contact) = &contact {
            sharing.book.contacts.retain(|other| other != contact);
            sharing.book.contacts.insert(0, contact.clone());
        }
        // Only the order and the limit are lost if this fails.
        let _ = sharing.book.save();
    });
    if missing.is_empty() {
        deliver(ui, ready, contact);
        return Ok(());
    }
    let recordings = missing.iter().map(|(_, source)| source.path.clone());
    editor::make_mp4s(ui, recordings.collect(), size, move |ui, saved| {
        for ((index, source), saved) in missing.into_iter().zip(saved) {
            ready[index] = saved.clone();
            let now = stamp(&saved);
            SHARING.with_borrow_mut(|sharing| sharing.made.push((source, saved, now)));
        }
        deliver(ui, ready, contact);
    });
    Ok(())
}

fn deliver(ui: &App, files: Vec<PathBuf>, contact: Option<Contact>) {
    if let Some(Contact {
        name,
        link: Link::Webhook(hook),
    }) = contact
    {
        return send(ui, files, name, hook);
    }
    let copied = clipboard::copy_files(&files);
    ui.set_note("".into());
    ui.set_notice("".into());
    if let Err(error) = copied {
        return ui.set_notice(error.into());
    }
    let what = count(files.len());
    let Some(Contact { name, link }) = contact else {
        return ui.set_note(format!("Copied {what}. Press Ctrl+V in a chat to paste.").into());
    };
    if let Link::Chat(place) = link {
        ui.set_note(format!("Copied {what}. Press Ctrl+V in the chat with {name}.").into());
        let start = match discord_installed() {
            true => "discord://-/channels/",
            false => "https://discord.com/channels/",
        };
        shell(
            &ui.as_weak(),
            Some(PathBuf::from(format!("{start}{place}"))),
            library::open,
        );
    }
}

/// Else Windows would ask for an app to open the address with.
fn discord_installed() -> bool {
    let mut length = 0;
    let scheme = w!("discord");
    let (flags, command) = (ASSOCF_IS_PROTOCOL, ASSOCSTR_COMMAND);
    unsafe { AssocQueryStringW(flags, command, scheme, None, None, &mut length) }.is_ok()
}

fn send(ui: &App, files: Vec<PathBuf>, name: String, hook: String) {
    let base = match std::env::var("LATCH_SHARE_URL") {
        Err(_) => "https://discord.com/".to_owned(),
        Ok(url) if Address::parse(&url).is_some_and(|address| !address.secure) => url,
        Ok(_) => return ui.set_notice("LATCH_SHARE_URL is not a local address.".into()),
    };
    let Some(cancelled) = editor::begin(ui, "Sending 0 %", true) else {
        return ui.set_notice("Wait until the other file is saved or sent.".into());
    };
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let url = format!("{base}api/webhooks/{hook}?wait=true");
        let mut shown = 0;
        let mut done = 0;
        let mut error = None;
        for file in &files {
            let mut progress = |share: f32| {
                let share = (done as f32 + share) / files.len() as f32;
                let percent = (share * 100.0) as u32;
                if percent != shown {
                    shown = percent;
                    let text = format!("Sending {percent} %");
                    let _ = weak
                        .upgrade_in_event_loop(move |ui| editor::show_progress(&ui, share, &text));
                }
            };
            if let Err(problem) = post(&url, file, &mut progress, &cancelled) {
                error = Some(problem);
                break;
            }
            done += 1;
        }
        let _ = weak.upgrade_in_event_loop(move |ui| {
            editor::end(&ui);
            match error {
                None => ui.set_note(format!("Sent {} to {name}.", count(files.len())).into()),
                Some(error) if done == 0 => ui.set_notice(error.into()),
                Some(error) => ui.set_notice(
                    format!("{done} of {} files were sent. {error}", files.len()).into(),
                ),
            }
        });
    });
}

/// Posts one file as a message.
fn post(
    url: &str,
    path: &Path,
    progress: &mut dyn FnMut(f32),
    cancelled: &AtomicBool,
) -> Result<(), String> {
    const UNREAD: &str = "The file could not be read.";
    let file = File::open(path).map_err(|_| UNREAD)?;
    let size = file.metadata().map_err(|_| UNREAD)?.len();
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
        "--{boundary}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"{name}\"\r\nContent-Type: {kind}\r\n\r\n"
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let length = (head.len() + tail.len()) as u64 + size;
    let length = u32::try_from(length).map_err(|_| TOO_LARGE)?;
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
        Ok(request) => answer(request.status),
        Err(Failure::Cancelled) => Err("Sending was cancelled.".into()),
        Err(Failure::File) => Err(UNREAD.into()),
        Err(Failure::NoAnswer | Failure::Unreadable) => Err(NO_ANSWER.into()),
    }
}

const TOO_LARGE: &str = "The file is too large for this channel. Export it with a smaller size.";

fn answer(status: u32) -> Result<(), String> {
    match status {
        200..300 => Ok(()),
        401 | 403 | 404 => {
            Err("The webhook of this channel no longer works. Remove it and add a new one.".into())
        }
        413 => Err(TOO_LARGE.into()),
        // shortcut: the user tries again, wait for `Retry-After` if many files are sent at once.
        429 => Err("Discord takes no more messages for a moment. Try again soon.".into()),
        _ => Err(format!(
            "Discord answered with error {status}. Try again later."
        )),
    }
}

pub fn connect(ui: &App) {
    let view = ui.global::<Library>();
    let weak = ui.as_weak();
    view.on_share({
        let weak = weak.clone();
        move |contact, limit| {
            let Some(ui) = weak.upgrade() else { return };
            match share(&ui, contact, &limit) {
                Ok(()) => ui.invoke_close_dialog(),
                Err(error) => ui.global::<Library>().set_problem(error.into()),
            }
        }
    });
    view.on_add_contact({
        let weak = weak.clone();
        move |name, link| {
            if let Some(ui) = weak.upgrade() {
                change(&ui, |book| book.add(&name, &link));
            }
        }
    });
    view.on_remove_contact(move |index| {
        if let Some(ui) = weak.upgrade() {
            change(&ui, |book| {
                if (index as usize) < book.contacts.len() {
                    book.contacts.remove(index as usize);
                }
                Ok(())
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use super::*;

    #[test]
    fn links_are_recognised() {
        let chat = |text: &str| Some(Link::Chat(text.into()));
        let hook = |text: &str| Some(Link::Webhook(text.into()));
        for (text, link) in [
            ("https://discord.com/channels/@me/123", chat("@me/123")),
            (
                " https://ptb.discord.com/channels/@me/123/456 ",
                chat("@me/123"),
            ),
            ("https://discord.com/channels/9/123/", chat("9/123")),
            (
                "https://discord.com/api/webhooks/12/a-B_3",
                hook("12/a-B_3"),
            ),
            (
                "https://discordapp.com/api/v10/webhooks/12/ab?wait=true",
                hook("12/ab"),
            ),
            ("http://discord.com/channels/@me/123", None),
            ("https://discord.com.example.com/channels/@me/123", None),
            ("https://example.com/api/webhooks/12/ab", None),
            ("https://discord.com/channels/@me", None),
            ("https://discord.com/channels/@me/12a", None),
            ("https://discord.com/api/webhooks/12/a%2Fb", None),
            ("https://discord.gg/abc", None),
            ("", None),
        ] {
            assert_eq!(Link::parse(text), link, "{text}");
        }
    }

    #[test]
    fn contacts_are_kept_and_webhooks_are_not_readable_in_the_file() {
        let mut book = Book::default();
        assert_eq!(book.limit, LIMIT);
        book.add("Clips", "https://discord.com/api/webhooks/12/SecretToken")
            .unwrap();
        book.add(" Sam ", "https://discord.com/channels/@me/123")
            .unwrap();
        assert!(
            book.add("sam", "https://discord.com/channels/@me/9")
                .is_err()
        );
        assert!(book.add("", "https://discord.com/channels/@me/9").is_err());
        assert!(book.add("Alex", "https://example.com/").is_err());
        assert_eq!(book.contacts[0].name, "Sam");
        let text = String::from_utf8(book.write().unwrap()).unwrap();
        assert!(text.contains("@me/123") && !text.contains("SecretToken"));
        assert_eq!(Book::read(text.as_bytes()), book);

        // One that cannot be decrypted is not shown and stays in the file, and a damaged file is not replaced.
        let broken = text.replace("\"webhook\": \"", "\"webhook\": \"00");
        assert_ne!(broken, text);
        let read = Book::read(broken.as_bytes());
        assert_eq!(read.contacts, book.contacts[..1]);
        assert_eq!(Book::read(&read.write().unwrap()), read);
        assert_eq!(read.unread.len(), 1);
        let damaged = Book::read(b"{");
        assert!(damaged.broken && damaged.save().is_err());
    }

    #[test]
    fn only_recordings_are_converted() {
        assert!(needs_mp4(Path::new("a.mkv")) && needs_mp4(Path::new("a.MKV")));
        assert!(!needs_mp4(Path::new("a.mp4")) && !needs_mp4(Path::new("a.png")));
    }

    /// Answers one request and gives what it got.
    fn serve(status: &'static str) -> (String, JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let (mut request, mut byte) = (Vec::new(), [0]);
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let head = String::from_utf8(request.clone()).unwrap().to_lowercase();
            let length = head.split("content-length: ").nth(1).unwrap();
            let length = length.split("\r\n").next().unwrap().parse().unwrap();
            let mut body = (&stream).take(length);
            body.read_to_end(&mut request).unwrap();
            let answer =
                format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}");
            stream.write_all(answer.as_bytes()).unwrap();
            request
        });
        (format!("http://127.0.0.1:{port}/hook"), server)
    }

    #[test]
    fn a_file_is_posted_as_it_is() {
        let path = std::env::temp_dir().join(format!("latch-share-{}.mp4", std::process::id()));
        let content: Vec<u8> = (0..300_000u32).map(|n| (n * 7 % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();
        let go = AtomicBool::new(false);
        let (url, server) = serve("200 OK");
        let mut last = 0.0;
        assert_eq!(post(&url, &path, &mut |share| last = share, &go), Ok(()));
        assert_eq!(last, 1.0);
        let request = server.join().unwrap();
        let text = String::from_utf8_lossy(&request);
        assert!(text.starts_with("POST /hook HTTP/1.1\r\n"));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(text.contains(&format!("name=\"files[0]\"; filename=\"{name}\"")));
        assert!(request.windows(content.len()).any(|part| part == content));

        let (url, server) = serve("413 Payload Too Large");
        assert_eq!(post(&url, &path, &mut |_| (), &go), Err(TOO_LARGE.into()));
        server.join().unwrap();
        let (url, _server) = serve("200 OK");
        let stop = AtomicBool::new(true);
        let error = post(&url, &path, &mut |_| (), &stop).unwrap_err();
        assert!(error.contains("cancelled"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_warning_names_the_limit_of_discord() {
        let folder = std::env::temp_dir().join(format!("latch-share-size-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let make = |name: &str, size: u64| {
            let path = folder.join(name);
            File::create(&path).unwrap().set_len(size).unwrap();
            path
        };
        let small = make("a.mp4", DISCORD_LIMIT);
        let large = make("b.mp4", DISCORD_LIMIT + 1);
        let recording = make("c.mkv", DISCORD_LIMIT * 2);
        assert_eq!(too_large(&[small.clone(), recording]), "");
        assert!(too_large(std::slice::from_ref(&large)).starts_with("This file has 2"));
        assert!(too_large(&[small, large]).starts_with("One file has more"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn answers_are_explained() {
        assert!(answer(200).is_ok() && answer(204).is_ok());
        assert_eq!(answer(413), Err(TOO_LARGE.into()));
        assert!(answer(404).unwrap_err().contains("no longer works"));
        assert!(answer(302).is_err() && answer(500).unwrap_err().contains("500"));
    }
}
