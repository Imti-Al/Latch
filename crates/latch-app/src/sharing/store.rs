//! The destinations that files can be sent to, in `share.json` in the data folder. What is needed to send to one
//! is encrypted there by Windows for this user.

use std::fmt;
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

use super::Connected;

/// Of the file.
const VERSION: u64 = 2;

/// In MB, for MP4s made of recordings.
const LIMIT: &str = "20";

/// In characters.
const NAME: usize = 60;

/// No learned limit goes below this.
const SMALLEST: u64 = 1 << 20;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Destination {
    /// Random hex.
    pub id: String,
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub place: String,
    #[serde(default)]
    pub favourite: bool,
    /// Unix seconds of the last file sent, 0 if none was.
    #[serde(default)]
    pub used: u64,
    /// In bytes, as learned from sending.
    #[serde(default)]
    pub limit: Option<u64>,
    /// The service no longer takes files for it.
    #[serde(default)]
    pub gone: bool,
    #[serde(with = "secret")]
    pub credential: String,
}

/// Without the credential.
impl fmt::Debug for Destination {
    fn fmt(&self, to: &mut fmt::Formatter) -> fmt::Result {
        to.debug_struct("Destination")
            .field("id", &self.id)
            .field("provider", &self.provider)
            .field("name", &self.name)
            .field("place", &self.place)
            .field("favourite", &self.favourite)
            .field("used", &self.used)
            .field("limit", &self.limit)
            .field("gone", &self.gone)
            .finish_non_exhaustive()
    }
}

impl Destination {
    /// The largest file in bytes that it is known or expected to take.
    pub fn largest(&self) -> u64 {
        let usual = || super::provider(&self.provider).map_or(0, |provider| provider.limit());
        self.limit.unwrap_or_else(usual)
    }
}

/// A contact of version 1. Chats have no webhook and are not destinations.
#[derive(Deserialize)]
struct Contact {
    name: String,
    link: Link,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Link {
    Chat(#[allow(dead_code)] String),
    Webhook(#[serde(with = "secret")] String),
}

#[derive(PartialEq)]
pub struct Store {
    /// The largest size of an MP4 made of a recording, in MB as typed.
    pub limit: String,
    pub destinations: Vec<Destination>,
    /// Entries that cannot be read, such as those of another Windows user. They stay in the file.
    unread: Vec<Value>,
    /// The file could not be read, so it is not replaced.
    broken: bool,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            limit: LIMIT.into(),
            destinations: Vec::new(),
            unread: Vec::new(),
            broken: false,
        }
    }
}

fn file() -> PathBuf {
    latch_shared::data_directory().join("share.json")
}

impl Store {
    pub fn load() -> Self {
        Self::load_from(&file())
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(text) => Self::read(&text),
            Err(error) => Self {
                broken: error.kind() != ErrorKind::NotFound,
                ..Self::default()
            },
        }
    }

    pub fn read(text: &[u8]) -> Self {
        let mut store = Self::default();
        let broken = Self {
            broken: true,
            ..Self::default()
        };
        let Ok(Value::Object(value)) = serde_json::from_slice(text) else {
            return broken;
        };
        // A newer version may keep things that this one would lose.
        let version = value.get("version").map_or(Some(1), Value::as_u64);
        let Some(version @ 1..=VERSION) = version else {
            return broken;
        };
        if let Some(limit) = value.get("limit").and_then(Value::as_str) {
            store.limit = limit.into();
        }
        let key = if version == 1 {
            "contacts"
        } else {
            "destinations"
        };
        let entries = match value.get(key) {
            None => return store,
            Some(Value::Array(entries)) => entries,
            Some(_) => return broken,
        };
        for entry in entries {
            store.read_entry(entry);
        }
        store
    }

    /// An entry of either version, as unreadable ones of version 1 are carried over as they are.
    fn read_entry(&mut self, entry: &Value) {
        if entry.get("link").is_none() {
            match Destination::deserialize(entry) {
                Ok(destination) => self.destinations.push(destination),
                Err(_) => self.unread.push(entry.clone()),
            }
            return;
        }
        match Contact::deserialize(entry) {
            Ok(Contact {
                name,
                link: Link::Webhook(credential),
            }) => {
                // The same at every load until it is saved, so that it can be referred to.
                let mut hasher = DefaultHasher::new();
                name.hash(&mut hasher);
                self.destinations.push(Destination {
                    id: format!("{:016x}", hasher.finish()),
                    provider: "discord".into(),
                    name: self.unique(&name),
                    place: String::new(),
                    favourite: false,
                    used: 0,
                    limit: None,
                    gone: false,
                    credential,
                });
            }
            Ok(Contact {
                link: Link::Chat(_),
                ..
            }) => (),
            Err(_) => self.unread.push(entry.clone()),
        }
    }

    fn write(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut entries = self
            .destinations
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        entries.extend(self.unread.iter().cloned());
        serde_json::to_vec_pretty(&json!({
            "version": VERSION,
            "limit": self.limit,
            "destinations": entries,
        }))
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&file())
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        if self.broken {
            return Err(
                "The list of destinations (share.json) could not be read, so it was not changed."
                    .into(),
            );
        }
        let new = path.with_extension("json.new");
        let text = self.write().map_err(|error| error.to_string())?;
        let folder = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::write(&new, text))
            .and_then(|()| std::fs::rename(&new, path))
            .map_err(|error| format!("The list could not be saved: {error}"))
    }

    fn taken(&self, name: &str) -> Option<&Destination> {
        let name = name.to_lowercase();
        let mut all = self.destinations.iter();
        all.find(|other| other.name.to_lowercase() == name)
    }

    /// The name, or the name with the first number that makes it new.
    fn unique(&self, name: &str) -> String {
        let cut = |text: &str, length: usize| -> String {
            let text: String = text.chars().take(length).collect();
            text.trim_end().into()
        };
        let name = match name.trim() {
            "" => "Destination",
            name => name,
        };
        let mut new = cut(name, NAME);
        let mut number = 1;
        while self.taken(&new).is_some() {
            number += 1;
            let end = format!(" {number}");
            new = cut(name, NAME - end.len()) + &end;
        }
        new
    }

    /// Gives the id of the new destination.
    pub fn add(&mut self, provider: &str, new: Connected) -> String {
        let id = format!("{:016x}", RandomState::new().hash_one(0));
        self.destinations.push(Destination {
            id: id.clone(),
            provider: provider.into(),
            name: self.unique(&new.name),
            place: new.place,
            favourite: false,
            used: 0,
            limit: None,
            gone: false,
            credential: new.credential,
        });
        id
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Enter a name.".into());
        }
        if name.chars().count() > NAME {
            return Err(format!("A name has at most {NAME} characters."));
        }
        if self.taken(name).is_some_and(|other| other.id != id) {
            return Err(format!("{name} is in the list already."));
        }
        let destination = self
            .get_mut(id)
            .ok_or("This destination is no longer in the list.")?;
        destination.name = name.into();
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Destination> {
        self.destinations.iter().find(|other| other.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Destination> {
        self.destinations.iter_mut().find(|other| other.id == id)
    }

    pub fn remove(&mut self, id: &str) {
        self.destinations.retain(|other| other.id != id);
    }

    /// Favourites first, then the one used last, then by name.
    pub fn listed(&self) -> Vec<&Destination> {
        let mut listed: Vec<&Destination> = self.destinations.iter().collect();
        listed.sort_by_cached_key(|one| {
            (
                !one.favourite,
                std::cmp::Reverse(one.used),
                one.name.to_lowercase(),
            )
        });
        listed
    }

    /// A file of `size` bytes arrived.
    pub fn sent(&mut self, id: &str, size: u64, now: u64) {
        let Some(destination) = self.get_mut(id) else {
            return;
        };
        destination.used = now;
        destination.gone = false;
        if size > destination.largest() {
            destination.limit = Some(size);
        }
    }

    /// A file of `size` bytes was refused as too large.
    pub fn too_large(&mut self, id: &str, size: u64) {
        let Some(destination) = self.get_mut(id) else {
            return;
        };
        if destination.largest() >= size {
            destination.limit = Some(size.saturating_sub(1).max(SMALLEST));
        }
    }
}

/// Encrypted by Windows for this user, as hex.
mod secret {
    use serde::{Deserialize, Deserializer, Serializer, de, ser};

    pub fn serialize<S: Serializer>(text: &str, to: S) -> Result<S::Ok, S::Error> {
        let data = super::protect(text.as_bytes(), true);
        let data = data
            .ok_or_else(|| ser::Error::custom("Windows could not encrypt what is kept secret"))?;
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
            .ok_or_else(|| de::Error::custom("not readable for this user"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: &str, credential: &str) -> Connected {
        Connected {
            credential: credential.into(),
            place: "7".into(),
            name: name.into(),
        }
    }

    fn names(store: &Store) -> Vec<&str> {
        store.listed().iter().map(|one| one.name.as_str()).collect()
    }

    fn hex(text: &str) -> String {
        let data = protect(text.as_bytes(), true).unwrap();
        data.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn destinations_are_kept_and_credentials_are_not_readable_in_the_file() {
        let folder = std::env::temp_dir().join(format!("latch-store-{}", std::process::id()));
        let path = folder.join("share.json");
        let mut store = Store::load_from(&path);
        assert!(store == Store::default() && store.limit == LIMIT);
        let id = store.add("discord", new("Clips", "12/SecretToken"));
        store.limit = "8".into();
        store.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 2") && !text.contains("SecretToken"));
        let read = Store::load_from(&path);
        assert!(read == store);
        assert_eq!(read.get(&id).unwrap().credential, "12/SecretToken");
        assert!(!format!("{:?}", read.get(&id)).contains("SecretToken"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn webhooks_of_version_1_become_destinations() {
        let old = json!({"limit": "9", "contacts": [
            {"name": "Sam", "link": {"chat": "@me/123"}},
            {"name": "Clips", "link": {"webhook": hex("12/ab")}},
            {"name": "Other", "link": {"webhook": "00"}},
        ]})
        .to_string();
        let store = Store::read(old.as_bytes());
        assert_eq!(store.limit, "9");
        assert_eq!(names(&store), ["Clips"]);
        let clips = &store.destinations[0];
        assert_eq!((&*clips.provider, &*clips.credential), ("discord", "12/ab"));
        assert!(Store::read(old.as_bytes()) == store);
        assert_eq!(store.unread.len(), 1);
        assert!(Store::read(&store.write().unwrap()) == store);
    }

    #[test]
    fn unreadable_entries_stay_and_a_damaged_file_is_not_replaced() {
        let mut store = Store::default();
        store.add("discord", new("One", "1/a"));
        store.add("discord", new("Two", "2/b"));
        let mut value: Value = serde_json::from_slice(&store.write().unwrap()).unwrap();
        value["destinations"][1]["credential"] = "00".into();
        let read = Store::read(value.to_string().as_bytes());
        assert_eq!(names(&read), ["One"]);
        assert_eq!(read.unread, [value["destinations"][1].clone()]);
        assert!(Store::read(&read.write().unwrap()) == read);

        let folder = std::env::temp_dir().join(format!("latch-damaged-{}", std::process::id()));
        let path = folder.join("share.json");
        std::fs::create_dir_all(&folder).unwrap();
        for text in ["{", r#"{"version":3}"#, r#"{"version":2,"destinations":1}"#] {
            std::fs::write(&path, text).unwrap();
            assert!(Store::load_from(&path).save_to(&path).is_err(), "{text}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn favourites_come_first_then_the_last_used() {
        let mut store = Store::default();
        let ids: Vec<String> = ["d", "c", "B", "a"]
            .iter()
            .map(|name| store.add("discord", new(name, "1/a")))
            .collect();
        assert_eq!(names(&store), ["a", "B", "c", "d"]);
        store.sent(&ids[0], 1, 10);
        store.sent(&ids[1], 1, 20);
        store.get_mut(&ids[2]).unwrap().favourite = true;
        assert_eq!(names(&store), ["B", "c", "d", "a"]);
        store.remove(&ids[2]);
        assert_eq!(names(&store), ["c", "d", "a"]);
    }

    #[test]
    fn names_stay_unique() {
        let mut store = Store::default();
        store.add("discord", new("Clips", "1/a"));
        let second = store.add("discord", new("clips", "2/b"));
        assert_eq!(store.get(&second).unwrap().name, "clips 2");
        assert!(store.rename(&second, " CLIPS ").is_err());
        assert!(store.rename(&second, "  ").is_err());
        assert!(store.rename(&second, &"x".repeat(61)).is_err());
        assert!(store.rename("none", "Free").is_err());
        store.rename(&second, " Clips 2 ").unwrap();
        assert_eq!(store.get(&second).unwrap().name, "Clips 2");
        let long = "x".repeat(70);
        store.add("discord", new(&long, "3/c"));
        let id = store.add("discord", new(&long, "4/d"));
        let name = &store.get(&id).unwrap().name;
        assert!(name.len() == NAME && name.ends_with(" 2"));
    }

    #[test]
    fn limits_are_learned_both_ways() {
        let mut store = Store::default();
        let id = store.add("discord", new("Clips", "1/a"));
        let largest = |store: &Store| store.get(&id).unwrap().largest();
        let usual = largest(&store);
        store.get_mut(&id).unwrap().gone = true;
        store.sent(&id, 100, 5);
        let one = store.get(&id).unwrap();
        assert!(!one.gone && one.used == 5 && one.limit.is_none());
        store.sent(&id, usual * 2, 6);
        assert_eq!(largest(&store), usual * 2);
        store.too_large(&id, usual);
        assert_eq!(largest(&store), usual - 1);
        store.too_large(&id, usual * 3);
        assert_eq!(largest(&store), usual - 1);
        store.too_large(&id, 10);
        assert_eq!(largest(&store), SMALLEST);
    }
}
