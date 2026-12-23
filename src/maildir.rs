//! Maildir storage: layout, flags, deduplication keys and atomic writes.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::himalaya::Flag;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A Maildir tree rooted at the destination directory.
#[derive(Clone, Debug)]
pub struct MaildirStore {
    root: PathBuf,
    dry_run: bool,
}

/// An existing Maildir file discovered while scanning a mailbox.
#[derive(Clone, Debug)]
pub struct ExistingFile {
    pub path: PathBuf,
}

/// Result of the initial scan of one Maildir.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Message key (`msgid:...` or `hash:...`) to existing file.
    pub files: HashMap<String, ExistingFile>,
    /// Non-fatal warnings about unreadable files.
    pub warnings: Vec<String>,
}

/// Outcome of comparing an existing file with the flags from Himalaya.
#[derive(Debug)]
pub enum FlagUpdate {
    Unchanged,
    Updated(PathBuf),
}

impl MaildirStore {
    /// Creates a store writing below `root`.
    pub fn new(root: impl Into<PathBuf>, dry_run: bool) -> Self {
        Self {
            root: root.into(),
            dry_run,
        }
    }

    /// Destination root chosen by the caller.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory of `mailbox_name` below the destination root.
    pub fn mailbox_dir(&self, mailbox_name: &str) -> PathBuf {
        self.root.join(encode_mailbox_name(mailbox_name))
    }

    /// Creates the destination and the `cur`/`new`/`tmp` directories of
    /// one mailbox. Does nothing in dry-run mode.
    pub fn ensure_mailbox(&self, mailbox_dir: &Path) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        for subdir in ["cur", "new", "tmp"] {
            let path = mailbox_dir.join(subdir);
            fs::create_dir_all(&path)
                .with_context(|| format!("cannot create Maildir directory `{}`", path.display()))?;
        }
        Ok(())
    }

    /// Scans existing `cur` and `new` files, indexing them by Message-ID
    /// (or by content hash when a message has no Message-ID).
    pub fn scan(&self, mailbox_dir: &Path) -> ScanResult {
        let mut result = ScanResult::default();

        for subdir in ["cur", "new"] {
            let dir = mailbox_dir.join(subdir);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    result
                        .warnings
                        .push(format!("cannot read `{}`: {err}", dir.display()));
                    continue;
                }
            };

            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        result
                            .warnings
                            .push(format!("cannot read entry in `{}`: {err}", dir.display()));
                        continue;
                    }
                };
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }

                match message_key_of_file(&path) {
                    Ok(key) => {
                        result.files.entry(key).or_insert(ExistingFile { path });
                    }
                    Err(err) => result
                        .warnings
                        .push(format!("cannot index `{}`: {err:#}", path.display())),
                }
            }
        }

        result
    }

    /// Atomically writes a new message into a mailbox.
    ///
    /// Messages without flags go to `new/<unique>`, anything carrying a
    /// flag goes to `cur/<unique>:2,<flags>`.
    pub fn write_message(&self, mailbox_dir: &Path, flags: &str, raw: &[u8]) -> Result<PathBuf> {
        if self.dry_run {
            return Ok(mailbox_dir.join("new").join("<dry-run>"));
        }

        self.ensure_mailbox(mailbox_dir)?;
        let unique = unique_basename();
        let (subdir, filename) = if flags.is_empty() {
            ("new", unique.clone())
        } else {
            ("cur", format!("{unique}:2,{flags}"))
        };
        let tmp_path = mailbox_dir.join("tmp").join(&unique);
        let final_path = mailbox_dir.join(subdir).join(&filename);

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = options
            .open(&tmp_path)
            .with_context(|| format!("cannot create `{}`", tmp_path.display()))?;

        let write_result = (|| -> Result<()> {
            set_private_permissions(&file)?;
            file.write_all(raw)
                .with_context(|| format!("cannot write `{}`", tmp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("cannot sync `{}`", tmp_path.display()))?;
            drop(file);

            if final_path.exists() {
                bail!("refusing to overwrite `{}`", final_path.display());
            }
            fs::rename(&tmp_path, &final_path).with_context(|| {
                format!(
                    "cannot move `{}` to `{}`",
                    tmp_path.display(),
                    final_path.display()
                )
            })?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(final_path)
    }

    /// Renames an existing file (and moves it between `new` and `cur`) so
    /// its filename matches `new_flags`.
    pub fn update_flags(
        &self,
        mailbox_dir: &Path,
        existing: &Path,
        new_flags: &str,
    ) -> Result<FlagUpdate> {
        let file_name = existing
            .file_name()
            .and_then(|name| name.to_str())
            .context("existing Maildir file name is not UTF-8")?;
        let parent_name = existing
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("cur");
        let (base, old_flags) = split_maildir_filename(file_name);

        // Files in `new` stay there only while they carry no flags; any
        // flagged message (seen or not) lives in `cur` with a `:2,` suffix.
        let target_subdir = if parent_name == "new" && new_flags.is_empty() {
            "new"
        } else {
            "cur"
        };
        let target_name = if new_flags.is_empty() {
            base.clone()
        } else {
            format!("{base}:2,{new_flags}")
        };
        let target = mailbox_dir.join(target_subdir).join(target_name);

        if target == existing && old_flags == new_flags {
            return Ok(FlagUpdate::Unchanged);
        }
        if self.dry_run {
            return Ok(FlagUpdate::Updated(target));
        }
        if target == existing {
            return Ok(FlagUpdate::Unchanged);
        }
        if target.exists() {
            bail!("refusing to overwrite `{}`", target.display());
        }

        fs::create_dir_all(target.parent().unwrap())
            .with_context(|| format!("cannot create `{}`", target.parent().unwrap().display()))?;
        fs::rename(existing, &target).with_context(|| {
            format!(
                "cannot rename `{}` to `{}`",
                existing.display(),
                target.display()
            )
        })?;
        Ok(FlagUpdate::Updated(target))
    }
}

/// Maps Himalaya v3 flags to the Maildir filename flag letters.
///
/// This follows Himalaya's own Maildir backend mapping, including
/// `forwarded` -> `P` (passed).
pub fn maildir_flags(flags: &[Flag]) -> String {
    let mut letters = Vec::new();

    for flag in flags {
        let mapped = flag.iana.as_deref().and_then(iana_to_maildir).or_else(|| {
            let raw = flag.raw.trim().to_ascii_lowercase();
            raw_to_maildir(&raw)
        });

        if let Some(letter) = mapped {
            letters.push(letter);
        }
    }

    letters.sort_unstable();
    letters.dedup();
    letters.into_iter().collect()
}

fn iana_to_maildir(iana: &str) -> Option<char> {
    match iana.to_ascii_lowercase().as_str() {
        "seen" => Some('S'),
        "answered" => Some('R'),
        "flagged" => Some('F'),
        "draft" => Some('D'),
        "deleted" => Some('T'),
        "forwarded" => Some('P'),
        _ => None,
    }
}

fn raw_to_maildir(raw: &str) -> Option<char> {
    match raw {
        "\\seen" | "seen" | "s" => Some('S'),
        "\\answered" | "answered" | "r" => Some('R'),
        "\\flagged" | "flagged" | "f" => Some('F'),
        "\\draft" | "draft" | "d" => Some('D'),
        "\\deleted" | "deleted" | "t" => Some('T'),
        "\\forwarded" | "forwarded" | "passed" | "p" => Some('P'),
        _ => None,
    }
}

/// Normalizes a Message-ID the same way Himalaya CLI v3 does: trims
/// whitespace and one wrapping pair of angle brackets.
pub fn normalize_message_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
}

/// Deduplication key from an envelope's normalized Message-ID.
pub fn message_id_key(raw: &str) -> Option<String> {
    normalize_message_id(raw).map(|id| format!("msgid:{id}"))
}

/// Deduplication key of raw RFC 5322 bytes: Message-ID when present,
/// otherwise a SHA-256 of the whole message.
pub fn raw_message_key(raw: &[u8]) -> String {
    match message_id_from_raw(raw) {
        Some(id) => format!("msgid:{id}"),
        None => format!("hash:{}", sha256_hex(raw)),
    }
}

/// Extracts `Message-ID` from an RFC 5322 header block.
pub fn message_id_from_raw(raw: &[u8]) -> Option<String> {
    let mut collecting = false;
    let mut value = Vec::new();

    for line in raw.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }

        if line[0] == b' ' || line[0] == b'\t' {
            if collecting {
                value.push(b' ');
                value.extend_from_slice(trim_ascii(line));
            }
            continue;
        }

        if collecting {
            break;
        }

        if let Some(colon) = line.iter().position(|&byte| byte == b':') {
            let name = trim_ascii(&line[..colon]);
            if name.eq_ignore_ascii_case(b"message-id") {
                collecting = true;
                value.extend_from_slice(trim_ascii(&line[colon + 1..]));
            }
        }
    }

    if !collecting {
        return None;
    }
    normalize_message_id(&String::from_utf8_lossy(&value))
}

fn message_key_of_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("cannot open `{}`", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut header = Vec::new();
    let mut line = Vec::new();

    // A generous cap for the header block; Message-ID normally appears
    // well within it and a malformed file cannot exhaust memory here.
    const MAX_HEADER_BYTES: usize = 1024 * 1024;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed.is_empty() {
            header.extend_from_slice(&line);
            break;
        }
        header.extend_from_slice(&line);
        if header.len() >= MAX_HEADER_BYTES {
            break;
        }
    }

    if let Some(id) = message_id_from_raw(&header) {
        return Ok(format!("msgid:{id}"));
    }

    // No Message-ID in the header block: hash the whole file.
    let bytes = fs::read(path).with_context(|| format!("cannot read `{}`", path.display()))?;
    Ok(format!("hash:{}", sha256_hex(&bytes)))
}

/// Splits a Maildir filename into its base and `:2,` flag letters.
pub fn split_maildir_filename(name: &str) -> (String, String) {
    match name.rfind(":2,") {
        Some(position) => (
            name[..position].to_string(),
            name[position + 3..].to_string(),
        ),
        None => (name.to_string(), String::new()),
    }
}

/// Encodes a mailbox name into one safe directory component.
///
/// `%` and every byte outside `[A-Za-z0-9._-]` is percent-encoded, so the
/// mapping is injective and cannot escape the destination root. Leading
/// dots are escaped so the directory is not hidden from tools scanning
/// the mail root. Overlong names are shortened with a hash suffix.
pub fn encode_mailbox_name(name: &str) -> String {
    if name.is_empty() {
        return "_".to_string();
    }

    let mut encoded = String::with_capacity(name.len());
    for (index, byte) in name.bytes().enumerate() {
        let safe = byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.';
        let leading_dot = index == 0 && byte == b'.';
        if safe && !leading_dot {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }

    if encoded.len() > 200 {
        let hash = fnv1a_64(name.as_bytes());
        let mut limit = encoded.len().min(180);
        while limit > 0 && !encoded.is_char_boundary(limit) {
            limit -= 1;
        }
        encoded.truncate(limit);
        encoded.push_str(&format!("~{hash:016x}"));
    }

    encoded
}

fn unique_basename() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let nanos = now.subsec_nanos();
    let pid = std::process::id();
    let counter = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let host = hostname();
    format!("{secs}.M{nanos}P{pid}C{counter}.{host}")
}

fn hostname() -> String {
    let raw = fs::read_to_string("/etc/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "localhost".to_string());
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "localhost".to_string()
    } else {
        sanitized
    }
}

#[cfg(unix)]
fn set_private_permissions(file: &File) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = file.metadata()?.permissions();
    permissions.set_mode(0o600);
    file.set_permissions(permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn set_private_permissions(_file: &File) -> Result<()> {
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b) if b.is_ascii_whitespace()) {
        bytes = &bytes[1..];
    }
    while matches!(bytes.last(), Some(b) if b.is_ascii_whitespace()) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(raw: &str, iana: Option<&str>) -> Flag {
        Flag {
            raw: raw.to_string(),
            iana: iana.map(str::to_string),
        }
    }

    #[test]
    fn maps_himalaya_flags_to_maildir_letters() {
        let flags = vec![
            flag("\\Seen", Some("seen")),
            flag("\\Flagged", Some("flagged")),
            flag("\\Answered", Some("answered")),
            flag("\\Draft", Some("draft")),
            flag("\\Deleted", Some("deleted")),
            flag("\\Forwarded", Some("forwarded")),
            flag("custom", None),
        ];
        assert_eq!(maildir_flags(&flags), "DFPRST");

        assert_eq!(maildir_flags(&[flag("\\Seen", None)]), "S");
        assert_eq!(maildir_flags(&[flag("$Junk", Some("junk"))]), "");
    }

    #[test]
    fn normalizes_message_ids_like_himalaya() {
        assert_eq!(
            normalize_message_id("  <abc@example.org> \r\n").as_deref(),
            Some("abc@example.org")
        );
        assert_eq!(
            normalize_message_id("abc@example.org").as_deref(),
            Some("abc@example.org")
        );
        assert_eq!(normalize_message_id(" <> "), None);
    }

    #[test]
    fn extracts_folded_message_id_from_headers() {
        let raw = b"From: a@b\r\nMessage-ID:\r\n <folded@example.org>\r\nSubject: hi\r\n\r\nbody";
        assert_eq!(
            message_id_from_raw(raw).as_deref(),
            Some("folded@example.org")
        );
    }

    #[test]
    fn keys_match_between_envelope_and_raw_message() {
        let raw = b"From: a@b\nMessage-ID: <same@example.org>\n\nbody";
        assert_eq!(
            message_id_key("same@example.org").as_deref(),
            Some("msgid:same@example.org")
        );
        assert_eq!(raw_message_key(raw), "msgid:same@example.org");

        let no_id = b"From: a@b\nSubject: no id\n\nbody";
        assert!(raw_message_key(no_id).starts_with("hash:"));
        assert_eq!(raw_message_key(no_id), raw_message_key(no_id));
    }

    #[test]
    fn splits_maildir_filename_flags() {
        assert_eq!(
            split_maildir_filename("123.M1.host:2,FS"),
            ("123.M1.host".to_string(), "FS".to_string())
        );
        assert_eq!(
            split_maildir_filename("123.M1.host"),
            ("123.M1.host".to_string(), String::new())
        );
    }

    #[test]
    fn encodes_mailbox_names_as_safe_unique_components() {
        assert_eq!(encode_mailbox_name("INBOX"), "INBOX");
        assert_eq!(encode_mailbox_name("Sent"), "Sent");
        assert_eq!(
            encode_mailbox_name("[Gmail]/All Mail"),
            "%5BGmail%5D%2FAll%20Mail"
        );
        assert_eq!(encode_mailbox_name(".."), "%2E.");
        assert!(!encode_mailbox_name("..").starts_with('.'));
        assert_eq!(encode_mailbox_name("A/B"), "A%2FB");
        assert_eq!(encode_mailbox_name("A%2FB"), "A%252FB");
        assert_ne!(encode_mailbox_name("A/B"), encode_mailbox_name("A%2FB"));

        let long = "x".repeat(300);
        let encoded = encode_mailbox_name(&long);
        assert!(encoded.len() <= 200);
        assert_ne!(encoded, encode_mailbox_name(&format!("{long}y")));
    }
}
