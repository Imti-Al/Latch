//! Sharing files with other services (ARCHITECTURE s8). It knows neither the window, nor exports, nor what a
//! service is like: `store` keeps the destinations, `queue` sends, and a service is a `Provider`.

pub mod discord;
pub mod queue;
mod signin;
pub mod store;

use std::path::Path;
use std::sync::atomic::AtomicBool;

/// A service that files can be sent to. All calls block, so they belong on threads of their own.
pub trait Provider: Sync {
    /// Kept in the file of destinations, so it never changes.
    fn id(&self) -> &'static str;
    /// As the user knows it.
    fn name(&self) -> &'static str;
    /// The largest file, in bytes, until a destination shows that it takes more or less.
    fn limit(&self) -> u64;
    /// Whether this copy of Latch can connect through the browser.
    fn can_connect(&self) -> bool;
    /// Lets the user choose a destination in the browser. Ends early when `cancelled` is set.
    fn connect(&self, cancelled: &AtomicBool) -> Result<Connected, String>;
    /// A destination from a link that the user pasted.
    fn from_link(&self, link: &str) -> Option<Connected>;
    /// `progress` gets the share sent so far, from 0 to 1.
    fn send(
        &self,
        credential: &str,
        file: &Path,
        progress: &mut dyn FnMut(f32),
        cancelled: &AtomicBool,
    ) -> Result<(), Refusal>;
    /// Whether the destination still exists, without anything appearing there.
    fn check(&self, credential: &str) -> Result<(), Refusal>;
    /// Deletes the destination at the service. One that is gone already is no error.
    fn delete(&self, credential: &str) -> Result<(), String>;
}

/// What a service gave for a new destination.
#[derive(Clone, PartialEq)]
pub struct Connected {
    /// All that is needed to send there. Never shown, logged or put in a message.
    pub credential: String,
    /// Tells whether two destinations are the same place; empty if not known.
    pub place: String,
    /// To begin with; the user can change it.
    pub name: String,
}

/// Why a file was not sent. The texts are for the user.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    TooLarge,
    /// The destination no longer exists or may not be used.
    Gone,
    Cancelled,
    /// Trying again may help.
    Failed(String),
}

pub const PROVIDERS: [&dyn Provider; 1] = [&discord::Discord];

pub fn provider(id: &str) -> Option<&'static dyn Provider> {
    PROVIDERS.into_iter().find(|provider| provider.id() == id)
}
