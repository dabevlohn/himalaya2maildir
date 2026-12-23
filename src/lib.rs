//! Fetch mail through Himalaya CLI v3 and store it in Maildir format.
//!
//! The crate is designed for one-way synchronization into a notmuch mail
//! root: each Himalaya mailbox gets its own `cur/new/tmp` Maildir, raw
//! RFC 5322 messages are fetched with `message read --raw`, and Maildir
//! filename flags mirror the server flags. Messages are deduplicated by
//! `Message-ID` (or a content hash when no `Message-ID` exists) so repeated
//! runs do not create duplicates.

pub mod himalaya;
pub mod maildir;
pub mod sync;
