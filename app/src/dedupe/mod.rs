//! Second copies of a song within one album: finding them, and setting
//! them aside.
//!
//! Tags only suggest which tracks might be copies; whether they are is
//! decided by comparing the decoded audio, and anything short of a clear
//! match comes back with a [`Doubt`] for the user to settle.
//!
//! Copies set aside move out of the library into a folder that mirrors it,
//! and can be put back. Nothing here deletes audio.

mod find;
mod journal;
mod store;

pub use find::{
    find_duplicates, may_hold_copies, Doubt, Extra, Report, Scope, Song, SongFile, Unlike,
};
pub use journal::SetAside;
pub use store::{resolve_dir, Outcome, Store};

#[cfg(all(test, unix))]
pub(crate) use store::{song, song_file};
