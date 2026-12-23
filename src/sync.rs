//! One-way synchronization: Himalaya CLI v3 -> Maildir.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Result};

use crate::{
    himalaya::{Envelope, HimalayaClient, ItemError},
    maildir::{maildir_flags, message_id_key, raw_message_key, FlagUpdate, MaildirStore},
};

/// Maximum number of ids per `himalaya message delete` command.
const DELETE_BATCH_SIZE: usize = 100;

/// Options controlling one sync run.
#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub page_size: u32,
    pub dry_run: bool,
    pub delete_read: bool,
    pub verbose: bool,
    pub quiet: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            page_size: 100,
            dry_run: false,
            delete_read: false,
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
    /// Read messages deleted from the server (or that would be deleted in
    /// dry-run mode).
    pub deleted: usize,
    /// Existing messages left untouched.
    pub unchanged: usize,
    /// Messages, deletions or listing entries that could not be handled.
    pub failed: usize,
}

impl MailboxStats {
    pub fn add(&mut self, other: &MailboxStats) {
        self.fetched += other.fetched;
        self.updated += other.updated;
        self.deleted += other.deleted;
        self.unchanged += other.unchanged;
        self.failed += other.failed;
    }
}

/// Synchronizes one mailbox into its own Maildir directory.
pub fn sync_mailbox(
    client: &mut impl HimalayaClient,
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
    let mut pending_deletes = Vec::new();
    let mut queued_delete_ids = HashSet::new();

    loop {
        let page =
            client.list_envelopes_page(mailbox_arg, options.page_size, page_token.as_deref())?;

        for error in &page.errors {
            report_item_error("envelope list error", error);
            stats.failed += 1;
        }

        for envelope in &page.envelopes {
            match process_envelope(
                client,
                store,
                &mailbox_dir,
                mailbox_arg,
                envelope,
                &mut existing,
                options,
                &mut stats,
            ) {
                Ok(()) => {
                    // Only delete after the message is safely local. Listing
                    // finishes first so deleting does not shift page tokens.
                    if options.delete_read && is_seen(envelope) {
                        if options.dry_run {
                            stats.deleted += 1;
                            if options.verbose {
                                eprintln!(
                                    "would delete read message {} from mailbox `{mailbox_name}` on server",
                                    envelope.id
                                );
                            }
                        } else if queued_delete_ids.insert(envelope.id.clone()) {
                            pending_deletes.push(envelope.id.clone());
                        }
                    }
                }
                Err(err) => {
                    eprintln!(
                        "error: mailbox `{mailbox_name}`, message `{}`: {err:#}",
                        envelope.id
                    );
                    stats.failed += 1;
                }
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

    if !pending_deletes.is_empty() {
        delete_messages_batched(
            client,
            mailbox_arg,
            mailbox_name,
            &pending_deletes,
            options,
            &mut stats,
        );
    }

    Ok(stats)
}

fn is_seen(envelope: &Envelope) -> bool {
    maildir_flags(&envelope.flags).contains('S')
}

fn delete_messages_batched(
    client: &mut impl HimalayaClient,
    mailbox_arg: &str,
    mailbox_name: &str,
    message_ids: &[String],
    options: &SyncOptions,
    stats: &mut MailboxStats,
) {
    for chunk in message_ids.chunks(DELETE_BATCH_SIZE) {
        match client.delete_messages(mailbox_arg, chunk) {
            Ok(result) => {
                let acted = result.count.max(result.ids.len());
                stats.deleted += acted;
                for error in &result.errors {
                    report_item_error(&format!("delete error in mailbox `{mailbox_name}`"), error);
                    stats.failed += 1;
                }
                if options.verbose {
                    eprintln!(
                        "deleted {acted} read message(s) from mailbox `{mailbox_name}` on server"
                    );
                }
            }
            Err(err) => {
                eprintln!(
                    "error: mailbox `{mailbox_name}`: cannot delete {} read message(s) from server: {err:#}",
                    chunk.len()
                );
                stats.failed += chunk.len();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_envelope(
    client: &mut impl HimalayaClient,
    store: &MaildirStore,
    mailbox_dir: &std::path::Path,
    mailbox_arg: &str,
    envelope: &Envelope,
    existing: &mut HashMap<String, crate::maildir::ExistingFile>,
    options: &SyncOptions,
    stats: &mut MailboxStats,
) -> Result<()> {
    let flags = maildir_flags(&envelope.flags);

    let known_key = envelope.message_id.as_deref().and_then(message_id_key);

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
                eprintln!("updated flags of {} -> {}", envelope_id, new_path.display());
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
