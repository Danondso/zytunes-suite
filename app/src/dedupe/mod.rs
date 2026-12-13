//! Finding second copies of a song within one album.
//!
//! Read-only: nothing here moves, writes or deletes a file. Tags only
//! suggest which tracks might be copies; whether they are is decided by
//! comparing the decoded audio, and anything short of a clear match comes
//! back with a [`Doubt`] for the user to settle.

mod find;

pub use find::{find_duplicates, Doubt, Extra, Report, Scope, Song, SongFile, Unlike};
