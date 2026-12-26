//! Updates from the releases on GitHub: looks for a newer one, downloads its installer, checks it and starts it.
//!
//! For tests, `LATCH_UPDATE_URL` gives the address of another list of releases. Only
//! `http://127.0.0.1:<port>/...` is accepted, and pages and downloads then have to come from that server too.
//!
//! shortcut: a release is protected by HTTPS and the SHA-256 that GitHub reports, not by a signature of its
//! own, sign the installer when there is a certificate.

use std::ffi::{OsString, c_void};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde::Deserialize;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData,
};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::core::{HSTRING, PCWSTR, w};

/// A release that is newer than this program.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// Without the `v` of the tag.
    pub version: String,
    /// Its page on GitHub.
    pub page: String,
    /// Address, size in bytes and SHA-256 (lower case hex) of the installer.
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

/// An installer that was downloaded and checked.
#[derive(Debug)]
pub struct Installer {
    path: PathBuf,
    /// Open without sharing writes or deletion, so the file cannot be swapped before it starts.
    _file: File,
}

/// The version of this program.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const LIST: &str = "https://api.github.com/repos/Imti-Al/Latch/releases?per_page=20";
const ORIGIN: &str = "https://github.com/Imti-Al/Latch/";
const LIST_LIMIT: usize = 2 * 1024 * 1024;

const NO_ANSWER: &str = "GitHub did not answer. Check the internet connection and try again.";
const INTERRUPTED: &str =
    "The download was interrupted. Check the internet connection and try again.";
const UNREADABLE: &str = "GitHub sent an answer that Latch does not understand. Try again later.";
const UNCHECKABLE: &str =
    "The new release cannot be checked, so Latch does not install it. Try again later.";
const MISMATCH: &str =
    "The downloaded installer does not match the release, so it was deleted. Try again.";

/// Whether this copy was installed, so that the installer would replace it.
pub fn installed() -> bool {
    std::env::current_exe().is_ok_and(|program| has_note(&program.with_file_name("installed.txt")))
}

/// The installer leaves this note beside the program. It begins with a byte order mark.
fn has_note(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .is_ok_and(|text| text.trim_start_matches('\u{feff}').starts_with("version="))
}

/// The newest release if it is newer than this program. Blocks.
pub fn check() -> Result<Option<Release>, String> {
    check_at(&Source::current()?, VERSION)
}

/// Blocks. `progress` gets the bytes so far; false cancels, which is an error too.
pub fn download(release: &Release, progress: impl FnMut(u64) -> bool) -> Result<Installer, String> {
    let folder = std::env::var_os("LOCALAPPDATA")
        .ok_or("The folder for downloads was not found.")
        .map(|data| Path::new(&data).join("Latch").join("updates"))?;
    download_into(&folder, &Source::current()?, release, progress)
}

/// Deletes the installer of an earlier update.
pub fn clean_up() {
    if let Some(data) = std::env::var_os("LOCALAPPDATA") {
        remove_old(&Path::new(&data).join("Latch").join("updates"));
    }
}

/// Starts the installer, which closes the app and the engine, replaces them and opens the app again. If it
/// ends while this app still runs, nothing was updated.
pub fn install(installer: Installer) -> Result<Child, String> {
    // This copy, whichever one was installed last.
    let own = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut target = OsString::from("/D=");
    target.push(own.parent().unwrap_or(&own));
    // Not the folder of the app: a program that runs there would keep it from being replaced.
    let folder = std::env::var_os("USERPROFILE").map_or_else(std::env::temp_dir, PathBuf::from);
    Command::new(&installer.path)
        .arg("/UPDATE")
        .arg(target)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("The installer could not be started: {error}"))
}

/// Where the list of releases is, and what the addresses in it have to start with.
#[derive(Debug, PartialEq)]
struct Source {
    list: String,
    origin: String,
}

impl Source {
    fn current() -> Result<Self, String> {
        match std::env::var_os("LATCH_UPDATE_URL") {
            None => Ok(Self {
                list: LIST.into(),
                origin: ORIGIN.into(),
            }),
            Some(url) => url.to_str().and_then(Self::local).ok_or_else(|| {
                "LATCH_UPDATE_URL has to start with http://127.0.0.1:<port>/".into()
            }),
        }
    }

    fn local(url: &str) -> Option<Self> {
        let address = Address::parse(url).filter(|address| !address.secure)?;
        Some(Self {
            list: url.into(),
            origin: format!("http://127.0.0.1:{}/", address.port),
        })
    }

    /// Only plain paths, so that nothing in the address can lead to another place.
    fn allows(&self, url: &str) -> bool {
        url.strip_prefix(&self.origin).is_some_and(|path| {
            !path.contains("..")
                && path
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._/".contains(&c))
        })
    }
}

/// By semantic versioning; the order of the fields gives the order of versions.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: [u64; 3],
    /// Pre-releases come before the version they lead to.
    stable: bool,
    identifiers: Vec<Identifier>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Version {
    /// `1.2.3` or `1.2.3-alpha.1`. It becomes part of a file name, so nothing else is accepted.
    fn parse(text: &str) -> Option<Self> {
        let (numbers, identifiers) = match text.split_once('-') {
            Some((numbers, identifiers)) => (numbers, Some(identifiers)),
            None => (text, None),
        };
        let numbers: Option<Vec<u64>> = numbers.split('.').map(number).collect();
        let identifiers: Option<Vec<Identifier>> = identifiers
            .into_iter()
            .flat_map(|text| text.split('.'))
            .map(Identifier::parse)
            .collect();
        let identifiers = identifiers?;
        Some(Self {
            numbers: numbers?.try_into().ok()?,
            stable: identifiers.is_empty(),
            identifiers,
        })
    }
}

impl Identifier {
    fn parse(text: &str) -> Option<Self> {
        if !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()) {
            return number(text).map(Self::Number);
        }
        let valid = |c: u8| c.is_ascii_alphanumeric() || c == b'-';
        (!text.is_empty() && text.bytes().all(valid)).then(|| Self::Text(text.into()))
    }
}

/// Digits only, without leading zeros.
fn number(text: &str) -> Option<u64> {
    let plain = text.bytes().all(|c| c.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    plain.then(|| text.parse().ok()).flatten()
}

#[derive(Deserialize)]
struct Entry {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
}

fn installer_name(version: &str) -> String {
    format!("Latch-Setup-{version}.exe")
}

fn check_at(source: &Source, own: &str) -> Result<Option<Release>, String> {
    let request = Request::get(&source.list)?;
    match request.status {
        200 => newest(&request.text()?, source, own),
        // There is nothing to offer yet.
        404 => Ok(None),
        status => Err(refusal(status)),
    }
}

fn refusal(status: u32) -> String {
    match status {
        403 | 429 => "GitHub does not take more requests for now. Try again later.".into(),
        _ => format!("GitHub answered with error {status}. Try again later."),
    }
}

/// The newest release in the list if it is newer than `own`. Pre-releases are only for pre-releases.
fn newest(list: &[u8], source: &Source, own: &str) -> Result<Option<Release>, String> {
    let own = Version::parse(own).ok_or("The version of this program is not valid.")?;
    let entries: Vec<Entry> = serde_json::from_slice(list).map_err(|_| UNREADABLE)?;
    let newest = entries
        .iter()
        .filter(|entry| !entry.draft)
        .filter_map(|entry| {
            let text = entry.tag_name.strip_prefix('v')?;
            let version = Version::parse(text)?;
            let name = installer_name(text);
            let asset = entry.assets.iter().find(|asset| asset.name == name)?;
            let wanted = !own.stable || (version.stable && !entry.prerelease);
            (wanted && version > own).then_some((version, text, entry, asset))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    let Some((_, version, entry, asset)) = newest else {
        return Ok(None);
    };
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(UNCHECKABLE)?;
    if asset.size == 0
        || !source.allows(&entry.html_url)
        || !source.allows(&asset.browser_download_url)
    {
        return Err(UNCHECKABLE.into());
    }
    Ok(Some(Release {
        version: version.into(),
        page: entry.html_url.clone(),
        url: asset.browser_download_url.clone(),
        size: asset.size,
        sha256: sha256.to_ascii_lowercase(),
    }))
}

fn download_into(
    folder: &Path,
    source: &Source,
    release: &Release,
    progress: impl FnMut(u64) -> bool,
) -> Result<Installer, String> {
    if Version::parse(&release.version).is_none() || !source.allows(&release.url) {
        return Err(UNCHECKABLE.into());
    }
    std::fs::create_dir_all(folder).map_err(not_saved)?;
    remove_old(folder);
    let path = folder.join(installer_name(&release.version));
    match fetch(&path, release, progress).and_then(|()| verified(&path, release)) {
        Ok(file) => Ok(Installer { path, _file: file }),
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            Err(error)
        }
    }
}

fn not_saved(error: std::io::Error) -> String {
    format!("The installer could not be saved: {error}")
}

/// Installers of earlier updates. One that still runs stays until the next time.
fn remove_old(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("Latch-Setup-") && name.ends_with(".exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn fetch(
    path: &Path,
    release: &Release,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<(), String> {
    let request = Request::get(&release.url)?;
    if request.status != 200 {
        return Err(refusal(request.status));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)
        .map_err(not_saved)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut done = 0;
    loop {
        // shortcut: a server that stalls delays this by up to the timeout, use asynchronous requests if
        // cancelling has to be immediate.
        if !progress(done) {
            return Err("The download was cancelled.".into());
        }
        let count = request.read(&mut buffer).ok_or(INTERRUPTED)?;
        if count == 0 {
            return Ok(());
        }
        done += count as u64;
        if done > release.size {
            return Err(MISMATCH.into());
        }
        file.write_all(&buffer[..count]).map_err(not_saved)?;
    }
}

/// Checks the file through the handle that then protects it.
fn verified(path: &Path, release: &Release) -> Result<File, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .map_err(not_saved)?;
    let size = file.metadata().map_err(not_saved)?.len();
    if size != release.size || sha256(&mut file).map_err(not_saved)? != release.sha256 {
        return Err(MISMATCH.into());
    }
    Ok(file)
}

fn sha256(data: &mut impl Read) -> std::io::Result<String> {
    struct Hash(BCRYPT_HASH_HANDLE);
    impl Drop for Hash {
        fn drop(&mut self) {
            let _ = unsafe { BCryptDestroyHash(self.0) };
        }
    }
    let mut hash = Hash(BCRYPT_HASH_HANDLE::default());
    let mut digest = [0; 32];
    let mut buffer = vec![0; 64 * 1024];
    unsafe {
        BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut hash.0, None, None, 0).ok()?;
        loop {
            let count = data.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            BCryptHashData(hash.0, &buffer[..count], 0).ok()?;
        }
        BCryptFinishHash(hash.0, &mut digest, 0).ok()?;
    }
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// `https://host/path`, or `http://127.0.0.1:port/path` for tests.
#[derive(Debug, PartialEq)]
struct Address<'a> {
    secure: bool,
    host: &'a str,
    port: u16,
    path: &'a str,
}

impl<'a> Address<'a> {
    fn parse(url: &'a str) -> Option<Self> {
        if !url.bytes().all(|c| c.is_ascii_graphic() && c != b'\\') {
            return None;
        }
        let (secure, rest) = match url.strip_prefix("https://") {
            Some(rest) => (true, rest),
            None => (false, url.strip_prefix("http://127.0.0.1:")?),
        };
        let (front, path) = rest.split_at(rest.find('/')?);
        let (host, port) = match secure {
            true => (front, 443),
            false => ("127.0.0.1", u16::try_from(number(front)?).ok()?),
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
    fn new(handle: *mut c_void) -> Result<Self, String> {
        match handle.is_null() {
            true => Err(NO_ANSWER.into()),
            false => Ok(Self(handle)),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// A request whose answer has begun. The fields close in this order.
struct Request {
    request: Handle,
    _connection: Handle,
    _session: Handle,
    status: u32,
}

impl Request {
    fn get(url: &str) -> Result<Self, String> {
        let address = Address::parse(url).ok_or(UNREADABLE)?;
        let (proxy, flags, redirects) = match address.secure {
            true => (
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                WINHTTP_FLAG_SECURE,
                WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
            ),
            false => (
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                WINHTTP_OPEN_REQUEST_FLAGS(0),
                WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
            ),
        };
        let none = PCWSTR::null();
        unsafe {
            let session = Handle::new(WinHttpOpen(w!("Latch"), proxy, none, none, 0))?;
            WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000).map_err(|_| NO_ANSWER)?;
            let host = HSTRING::from(address.host);
            let connection = Handle::new(WinHttpConnect(session.0, &host, address.port, 0))?;
            let request = Handle::new(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(address.path),
                none,
                none,
                std::ptr::null(),
                flags,
            ))?;
            let mut status = 0u32;
            let mut size = size_of::<u32>() as u32;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&redirects.to_ne_bytes()),
            )
            .and_then(|()| WinHttpSendRequest(request.0, None, None, 0, 0, 0))
            .and_then(|()| WinHttpReceiveResponse(request.0, std::ptr::null_mut()))
            .and_then(|()| {
                WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                    none,
                    Some((&raw mut status).cast()),
                    &mut size,
                    std::ptr::null_mut(),
                )
            })
            .map_err(|_| NO_ANSWER)?;
            Ok(Self {
                request,
                _connection: connection,
                _session: session,
                status,
            })
        }
    }

    /// The next bytes of the answer, 0 at its end.
    fn read(&self, buffer: &mut [u8]) -> Option<usize> {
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

    fn text(&self) -> Result<Vec<u8>, String> {
        let mut text = Vec::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            match self.read(&mut buffer).ok_or(NO_ANSWER)? {
                0 => return Ok(text),
                count => text.extend_from_slice(&buffer[..count]),
            }
            if text.len() > LIST_LIMIT {
                return Err(UNREADABLE.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use serde_json::{Value, json};

    use super::*;

    fn github() -> Source {
        Source {
            list: LIST.into(),
            origin: ORIGIN.into(),
        }
    }

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn entry(origin: &str, version: &str) -> Value {
        json!({
            "tag_name": format!("v{version}"),
            "html_url": format!("{origin}releases/tag/v{version}"),
            "draft": false,
            "prerelease": version.contains('-'),
            "assets": [
                { "name": "Latch.zip", "size": 1, "browser_download_url": "x", "digest": null },
                {
                    "name": format!("Latch-Setup-{version}.exe"),
                    "size": 5,
                    "browser_download_url": format!("{origin}releases/download/v{version}/Latch-Setup-{version}.exe"),
                    "digest": format!("sha256:{}", "AB".repeat(32)),
                },
            ],
        })
    }

    fn found(entries: Value, own: &str) -> Result<Option<String>, String> {
        newest(entries.to_string().as_bytes(), &github(), own)
            .map(|release| release.map(|release| release.version))
    }

    /// Answers every request with the same status and body, and gives its address.
    fn serve(status: &'static str, body: Vec<u8>) -> Source {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    request.push(byte[0]);
                }
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Source::local(&format!("http://127.0.0.1:{port}/releases?per_page=20")).unwrap()
    }

    fn offered(source: &Source, data: &[u8]) -> Release {
        Release {
            version: "9.0.0-beta.1".into(),
            page: source.origin.clone(),
            url: format!("{}setup.exe", source.origin),
            size: data.len() as u64,
            sha256: sha256(&mut &*data).unwrap(),
        }
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let name = format!("latch-update-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            Self(folder)
        }

        fn files(&self) -> Vec<String> {
            let entries = std::fs::read_dir(&self.0).unwrap().flatten();
            let mut names: Vec<_> = entries
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn versions_are_in_order() {
        let order = [
            "0.1.0-1",
            "0.1.0-alpha",
            "0.1.0-alpha.1",
            "0.1.0-alpha.2",
            "0.1.0-alpha.10",
            "0.1.0-alpha.x",
            "0.1.0-beta.1",
            "0.1.0",
            "0.1.1-alpha.1",
            "0.2.0",
            "0.10.0",
            "1.0.0",
        ];
        for pair in order.windows(2) {
            assert!(version(pair[0]) < version(pair[1]), "{pair:?}");
        }
        assert!(Version::parse(VERSION).is_some());
    }

    #[test]
    fn other_versions_are_refused() {
        for text in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1..3",
            "+1.2.3",
            "01.2.3",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3-01",
            "1.2.3+4",
            "1.2.3-a/b",
            "1.2.3-..\\a",
            "1.2.3-a b",
            "1.2.3-ä",
            "99999999999999999999.0.0",
            "v1.2.3",
        ] {
            assert_eq!(Version::parse(text), None, "{text}");
        }
    }

    #[test]
    fn the_newest_release_is_offered() {
        let all = ["0.1.0-alpha.2", "0.1.0-alpha.10", "0.1.0-alpha.9"];
        let list = json!(all.map(|version| entry(ORIGIN, version)));
        assert_eq!(
            found(list.clone(), "0.1.0-alpha.1"),
            Ok(Some(all[1].into()))
        );
        assert_eq!(found(list.clone(), "0.1.0-alpha.10"), Ok(None));
        assert_eq!(found(list, "0.0.9"), Ok(None));
        assert_eq!(found(json!([]), "0.1.0"), Ok(None));

        let release = newest(
            json!([entry(ORIGIN, "0.2.0")]).to_string().as_bytes(),
            &github(),
            "0.1.0",
        );
        let release = release.unwrap().unwrap();
        assert_eq!(release.page, format!("{ORIGIN}releases/tag/v0.2.0"));
        assert!(release.url.ends_with("/v0.2.0/Latch-Setup-0.2.0.exe"));
        assert_eq!((release.size, release.sha256), (5, "ab".repeat(32)));
    }

    #[test]
    fn stable_programs_stay_stable() {
        let mut marked = entry(ORIGIN, "0.4.0");
        marked["prerelease"] = json!(true);
        let list = json!([
            marked,
            entry(ORIGIN, "0.3.0-alpha.1"),
            entry(ORIGIN, "0.2.0")
        ]);
        assert_eq!(found(list.clone(), "0.1.0"), Ok(Some("0.2.0".into())));
        assert_eq!(found(list, "0.1.0-alpha.1"), Ok(Some("0.4.0".into())));
    }

    #[test]
    fn unusable_releases_are_skipped() {
        let mut draft = entry(ORIGIN, "0.9.0");
        draft["draft"] = json!(true);
        let mut nameless = entry(ORIGIN, "0.8.0");
        nameless["tag_name"] = json!("nightly");
        let mut empty = entry(ORIGIN, "0.7.0");
        empty["assets"] = json!([]);
        let list = json!([draft, nameless, empty, entry(ORIGIN, "0.2.0")]);
        assert_eq!(found(list, "0.1.0"), Ok(Some("0.2.0".into())));
    }

    #[test]
    fn a_release_that_cannot_be_checked_is_an_error() {
        let changes = [
            ("digest", json!(null)),
            ("digest", json!("md5:abcd")),
            ("digest", json!("sha256:abcd")),
            ("digest", json!(format!("sha256:{}", "xy".repeat(32)))),
            ("size", json!(0)),
            (
                "browser_download_url",
                json!("https://example.com/Latch-Setup-0.2.0.exe"),
            ),
        ];
        for (field, value) in changes {
            let mut entry = entry(ORIGIN, "0.2.0");
            entry["assets"][1][field] = value;
            assert_eq!(
                found(json!([entry]), "0.1.0"),
                Err(UNCHECKABLE.into()),
                "{field}"
            );
        }
        let mut entry = entry(ORIGIN, "0.2.0");
        entry["html_url"] = json!("https://github.com/other/Latch/");
        assert_eq!(found(json!([entry]), "0.1.0"), Err(UNCHECKABLE.into()));
        for text in ["", "<html>", "{}", r#"[{"tag_name":"v9.0.0"}]"#] {
            assert_eq!(
                newest(text.as_bytes(), &github(), "0.1.0"),
                Err(UNREADABLE.into())
            );
        }
    }

    #[test]
    fn only_addresses_of_the_repository_are_allowed() {
        assert!(github().allows("https://github.com/Imti-Al/Latch/releases/tag/v1.0.0-a.1"));
        for url in [
            "http://github.com/Imti-Al/Latch/a",
            "https://github.com/Imti-Al/Latch",
            "https://github.com/Imti-Al/Latch-other/a",
            "https://github.com/Imti-Al/Latch/../../other/a",
            "https://github.com/Imti-Al/Latch/%2e%2e/a",
            "https://github.com/Imti-Al/Latch/a\\b",
            "https://github.com@example.com/Imti-Al/Latch/a",
            "http://127.0.0.1:80/a",
        ] {
            assert!(!github().allows(url), "{url}");
        }
    }

    #[test]
    fn only_a_local_server_can_replace_github() {
        let source = Source::local("http://127.0.0.1:8080/list.json?a=1").unwrap();
        assert_eq!(source.origin, "http://127.0.0.1:8080/");
        assert!(source.allows("http://127.0.0.1:8080/Latch-Setup-1.0.0.exe"));
        assert!(!source.allows("http://127.0.0.1:8081/a"));
        assert!(!source.allows("https://github.com/Imti-Al/Latch/a"));
        for url in [
            "",
            "http://127.0.0.1/a",
            "http://127.0.0.1:/a",
            "http://127.0.0.1:0/a",
            "http://127.0.0.1:80",
            "http://127.0.0.1:65616/a",
            "http://127.0.0.1:80@example.com/a",
            "http://127.0.0.1:80\\@example.com/a",
            "http://127.0.0.1:80#@example.com/a",
            "http://127.0.0.1:80?@example.com/a",
            "http://127.0.0.1.example.com:80/a",
            "http://user@127.0.0.1:80/a",
            "http://localhost:80/a",
            "https://127.0.0.1:80/a",
            "https://example.com/a",
            "HTTP://127.0.0.1:80/a",
            " http://127.0.0.1:80/a",
            "http://127.0.0.1:80/a\r\nHost: b",
        ] {
            assert_eq!(Source::local(url), None, "{url}");
        }
    }

    #[test]
    fn the_list_comes_from_the_server() {
        // The addresses in the list are those of GitHub, which a local server must not name.
        let list = json!([entry(ORIGIN, "0.2.0")]).to_string().into_bytes();
        assert_eq!(
            check_at(&serve("200 OK", list), "0.1.0"),
            Err(UNCHECKABLE.into())
        );
        let check = |status, body: &[u8]| check_at(&serve(status, body.to_vec()), "0.1.0");
        assert_eq!(check("200 OK", b"[]"), Ok(None));
        assert_eq!(check("404 Not Found", b"{}"), Ok(None));
        for status in ["403 Forbidden", "429 Too Many Requests"] {
            assert!(check(status, b"{}").unwrap_err().contains("more requests"));
        }
        assert!(check("500 Error", b"").unwrap_err().contains("500"));
        assert_eq!(
            check("200 OK", &vec![b' '; LIST_LIMIT + 1]),
            Err(UNREADABLE.into())
        );

        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let source = Source::local(&format!("http://127.0.0.1:{closed}/")).unwrap();
        assert_eq!(check_at(&source, "0.1.0"), Err(NO_ANSWER.into()));
    }

    #[test]
    fn a_good_installer_is_kept_and_protected() {
        let folder = Folder::new("good");
        std::fs::create_dir_all(&folder.0).unwrap();
        for name in [
            "Latch-Setup-0.0.1.exe",
            "Latch-Setup-notes.txt",
            "other.exe",
        ] {
            std::fs::write(folder.0.join(name), "old").unwrap();
        }
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let source = serve("200 OK", data.clone());
        let release = offered(&source, &data);
        let mut last = 0;
        let installer = download_into(&folder.0, &source, &release, |bytes| {
            assert!(bytes >= last);
            last = bytes;
            true
        })
        .unwrap();
        assert_eq!(last, release.size);
        assert_eq!(std::fs::read(&installer.path).unwrap(), data);
        assert!(
            OpenOptions::new()
                .write(true)
                .open(&installer.path)
                .is_err()
        );
        assert!(std::fs::remove_file(&installer.path).is_err());
        assert!(std::fs::rename(&installer.path, folder.0.join("a")).is_err());
        let names = [
            "Latch-Setup-9.0.0-beta.1.exe",
            "Latch-Setup-notes.txt",
            "other.exe",
        ];
        assert_eq!(folder.files(), names);
    }

    #[test]
    fn a_bad_download_is_deleted() {
        let folder = Folder::new("bad");
        let source = serve("200 OK", b"installer".to_vec());
        let good = offered(&source, b"installer");
        let try_it = |release: &Release, go_on: bool| {
            let error = download_into(&folder.0, &source, release, |_| go_on).unwrap_err();
            assert!(folder.files().is_empty());
            error
        };
        assert_eq!(try_it(&offered(&source, b"Installer"), true), MISMATCH);
        for size in [good.size - 1, good.size + 1] {
            assert_eq!(
                try_it(
                    &Release {
                        size,
                        ..good.clone()
                    },
                    true
                ),
                MISMATCH
            );
        }
        assert_eq!(try_it(&good, false), "The download was cancelled.");
        let url = format!("{ORIGIN}setup.exe");
        assert_eq!(
            try_it(
                &Release {
                    url,
                    ..good.clone()
                },
                true
            ),
            UNCHECKABLE
        );

        let source = serve("404 Not Found", b"installer".to_vec());
        let release = offered(&source, b"installer");
        let error = download_into(&folder.0, &source, &release, |_| true).unwrap_err();
        assert!(error.contains("404"));
        assert!(folder.files().is_empty());
    }

    #[test]
    fn a_checked_installer_can_be_started() {
        let folder = Folder::new("start");
        // Prints a line about the unknown argument and ends.
        let program =
            Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/whoami.exe");
        let data = std::fs::read(program).unwrap();
        let source = serve("200 OK", data.clone());
        let installer = download_into(&folder.0, &source, &offered(&source, &data), |_| true);
        let installer = installer.unwrap();
        let path = installer.path.clone();
        install(installer).unwrap().wait().unwrap();
        // The file can be deleted once the program has ended.
        for _ in 0..100 {
            if std::fs::remove_file(&path).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the program did not end");
    }

    #[test]
    fn the_note_of_the_installer_is_recognised() {
        let folder = Folder::new("note");
        std::fs::create_dir_all(&folder.0).unwrap();
        let file = folder.0.join("installed.txt");
        assert!(!has_note(&file));
        std::fs::write(&file, "\u{feff}version=0.1.0\r\nbuilt=now").unwrap();
        assert!(has_note(&file));
        std::fs::write(&file, "something else\r\n").unwrap();
        assert!(!has_note(&file));
        std::fs::write(&file, "version=0.1.0-alpha.1\r\n").unwrap();
        assert!(has_note(&file));
    }
}
