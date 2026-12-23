//! One-way synchronization: Himalaya CLI v3 -> Maildir.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};

use crate::{
    himalaya::{Envelope, Himalaya, ItemError},
    maildir::{
        maildir_flags, message_id_key, raw_message_key, FlagUpdate, MaildirStore,
    },
};

/// Options controlling one sync run.
#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub page_size: u32,
    pub dry_run: bool,
    pub verbose: bool,
    pub quiet: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            page_size: 100,
            dry_run: false,
            verbose: false,
            quiet: false,
        }
    }
}

/// Counters for one mailbox.
#[derive(Clone, Debug, Default)]
pub struct MailboxStats {
    /// Messages newly written (or that would be fetched in dry-run mode).
    pub fetched: usize,
    /// Existing messages whose Maildir flags were renamed.
    pub updated: usize,
    /// Existing messages left untouched.
    pub unchanged: usize,
    /// Messages or listing entries that could not be handled.
    pub failed: usize,
}

impl MailboxStats {
    pub fn add(&mut self, other: &MailboxStats) {
        self.fetched += other.fetched;
        self.updated += other.updated;
        self.unchanged += other.unchanged;
        self.failed += other.failed;
    }
}

/// Synchronizes one mailbox into its own Maildir directory.
pub fn sync_mailbox(
    client: &Himalaya,
    store: &MaildirStore,
    mailbox_arg: &str,
    mailbox_name: &str,
    options: &SyncOptions,
) -> Result<MailboxStats> {
    let mailbox_dir = store.mailbox_dir(mailbox_name);
    store.ensure_mailbox(&mailbox_dir)?;

    let scan = store.scan(&mailbox_dir);
    for warning in scan.warnings {
        eprintln!("warning: {warning}");
    }
    let mut existing = scan.files;
    let mut stats = MailboxStats::default();

    let mut seen_tokens = HashSet::new();
    let mut page_token: Option<String> = None;

    loop {
        let page = client.list_envelopes_page(mailbox_arg, options.page_size, page_token.as_deref())?;

        for error in &page.errors {
            report_item_error("envelope list error", error);
            stats.failed += 1;
        }

        for envelope in &page.envelopes {
            if let Err(err) = process_envelope(
                client,
                store,
                &mailbox_dir,
                mailbox_arg,
                envelope,
                &mut existing,
                options,
                &mut stats,
            ) {
                eprintln!(
                    "error: mailbox `{mailbox_name}`, message `{}`: {err:#}",
                    envelope.id
                );
                stats.failed += 1;
            }
        }

        match page.next_page {
            Some(token) if !token.is_empty() => {
                if !seen_tokens.insert(token.clone()) {
                    bail!("Himalaya repeated page token `{token}` while listing `{mailbox_name}`");
                }
                page_token = Some(token);
            }
            _ => break,
        }
    }

    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn process_envelope(
    client: &Himalaya,
    store: &MaildirStore,
    mailbox_dir: &std::path::Path,
    mailbox_arg: &str,
    envelope: &Envelope,
    existing: &mut HashMap<String, crate::maildir::ExistingFile>,
    options: &SyncOptions,
    stats: &mut MailboxStats,
) -> Result<()> {
    let flags = maildir_flags(&envelope.flags);

    let known_key = envelope
        .message_id
        .as_deref()
        .and_then(message_id_key);

    if let Some(key) = &known_key {
        if let Some(file) = existing.get_mut(key) {
            update_existing(
                store,
                mailbox_dir,
                file,
                &flags,
                options,
                stats,
                &envelope.id,
            )?;
            return Ok(());
        }
    }

    if options.dry_run {
        stats.fetched += 1;
        if options.verbose {
            eprintln!(
                "would fetch {} ({}) flags={}",
                envelope.id,
                known_key.as_deref().unwrap_or("unknown key"),
                if flags.is_empty() { "-" } else { &flags }
            );
        }
        return Ok(());
    }

    let raw = client.read_raw(mailbox_arg, &envelope.id)?;
    let key = raw_message_key(&raw);

    if existing.contains_key(&key) {
        {
            let file = existing.get_mut(&key).unwrap();
            update_existing(
                store,
                mailbox_dir,
                file,
                &flags,
                options,
                stats,
                &envelope.id,
            )?;
        }
        if let Some(known) = &known_key {
            if let Some(entry) = existing.get(&key).cloned() {
                existing.insert(known.clone(), entry);
            }
        }
        return Ok(());
    }

    let path = store.write_message(mailbox_dir, &flags, &raw)?;
    let entry = crate::maildir::ExistingFile { path };
    existing.insert(key.clone(), entry.clone());
    if let Some(known) = &known_key {
        existing.insert(known.clone(), entry);
    }
    stats.fetched += 1;

    if options.verbose {
        eprintln!(
            "fetched {} -> {} flags={}",
            envelope.id,
            key,
            if flags.is_empty() { "-" } else { &flags }
        );
    }

    Ok(())
}

fn update_existing(
    store: &MaildirStore,
    mailbox_dir: &std::path::Path,
    file: &mut crate::maildir::ExistingFile,
    flags: &str,
    options: &SyncOptions,
    stats: &mut MailboxStats,
    envelope_id: &str,
) -> Result<()> {
    match store.update_flags(mailbox_dir, &file.path, flags)? {
        FlagUpdate::Unchanged => {
            stats.unchanged += 1;
        }
        FlagUpdate::Updated(new_path) => {
            if options.dry_run {
                if options.verbose {
                    eprintln!(
                        "would update flags of {} -> {}",
                        envelope_id,
                        new_path.display()
                    );
                }
            } else if options.verbose {
                eprintln!(
                    "updated flags of {} -> {}",
                    envelope_id,
                    new_path.display()
                );
            }
            file.path = new_path;
            stats.updated += 1;
        }
    }
    Ok(())
}

fn report_item_error(prefix: &str, error: &ItemError) {
    eprintln!("warning: {prefix}: {error}");
}
