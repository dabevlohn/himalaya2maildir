use std::{collections::HashSet, env, path::PathBuf, process::ExitCode};

use anyhow::{bail, Context, Result};
use clap::Parser;

use himalaya_maildir::{
    himalaya::{Himalaya, HimalayaClient},
    maildir::MaildirStore,
    sync::{sync_mailbox, MailboxStats, SyncOptions},
};

/// Pull mail through Himalaya CLI v3 into a Maildir tree for notmuch.
#[derive(Debug, Parser)]
#[command(name = "himalaya-maildir", version, about)]
struct Cli {
    /// Destination directory (defaults to the current directory)
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,

    /// Himalaya account name (passed as `--account`)
    #[arg(short = 'a', long)]
    account: Option<String>,

    /// Himalaya configuration file (passed as `--config`)
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Mailbox to sync; may be repeated. Default: all account mailboxes
    #[arg(short = 'm', long = "mailbox", value_name = "NAME")]
    mailboxes: Vec<String>,

    /// Himalaya executable
    #[arg(long, default_value = "himalaya", env = "HIMALAYA_EXECUTABLE")]
    himalaya: PathBuf,

    /// Number of envelopes requested per Himalaya page
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    page_size: u32,

    /// Delete messages marked as read (seen) on the server after they are
    /// safely stored locally
    #[arg(long = "delete-read", visible_alias = "delete-seen")]
    delete_read: bool,

    /// Show what would be fetched, renamed or deleted without changing
    /// local or server state
    #[arg(long)]
    dry_run: bool,

    /// Print every processed message
    #[arg(short, long)]
    verbose: bool,

    /// Suppress per-mailbox progress lines
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,
}

struct Target {
    /// Name passed to Himalaya's `--mailbox`.
    arg: String,
    /// Name used for the destination directory.
    name: String,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let destination = match cli.path {
        Some(path) => path,
        None => env::current_dir().context("cannot determine current directory")?,
    };
    if destination.exists() && !destination.is_dir() {
        bail!(
            "destination `{}` exists and is not a directory",
            destination.display()
        );
    }

    let himalaya = Himalaya::new(cli.himalaya.into_os_string())
        .with_config(cli.config)
        .with_account(cli.account);
    // One persistent REPL process keeps the account's mail-server
    // connection open for every listing and message read.
    let mut client = himalaya.start_session()?;

    let targets = resolve_targets(&mut client, &cli.mailboxes)?;
    if targets.is_empty() {
        bail!("no mailboxes to sync");
    }

    if !cli.dry_run {
        std::fs::create_dir_all(&destination)
            .with_context(|| format!("cannot create destination `{}`", destination.display()))?;
    }

    let store = MaildirStore::new(destination.clone(), cli.dry_run);
    let options = SyncOptions {
        page_size: cli.page_size,
        dry_run: cli.dry_run,
        delete_read: cli.delete_read,
        verbose: cli.verbose,
        quiet: cli.quiet,
    };

    let mut total = MailboxStats::default();
    for target in &targets {
        if cli.verbose {
            eprintln!(
                "syncing mailbox `{}` -> {}",
                target.name,
                store.mailbox_dir(&target.name).display()
            );
        }
        let stats = sync_mailbox(&mut client, &store, &target.arg, &target.name, &options)?;
        total.add(&stats);
        if !cli.quiet {
            println!("{}: {}", target.name, format_stats(&stats, cli.dry_run));
        }
    }

    if cli.dry_run {
        println!(
            "Would store in {}: {}",
            destination.display(),
            format_stats(&total, true)
        );
    } else {
        println!(
            "Stored in {}: {}",
            destination.display(),
            format_stats(&total, false)
        );
    }

    if total.failed > 0 {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn format_stats(stats: &MailboxStats, dry_run: bool) -> String {
    let fetched = if dry_run {
        format!("{} would fetch", stats.fetched)
    } else {
        format!("{} fetched", stats.fetched)
    };
    let updated = if dry_run {
        format!("{} flags would update", stats.updated)
    } else {
        format!("{} flags updated", stats.updated)
    };
    let deleted = if dry_run {
        format!("{} would delete", stats.deleted)
    } else {
        format!("{} deleted", stats.deleted)
    };
    format!(
        "{fetched}, {updated}, {deleted}, {} unchanged, {} failed",
        stats.unchanged, stats.failed
    )
}

fn resolve_targets(client: &mut impl HimalayaClient, requested: &[String]) -> Result<Vec<Target>> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();

    if requested.is_empty() {
        let list = client.list_mailboxes()?;
        for error in list.errors {
            eprintln!("warning: mailbox list error: {error}");
        }
        for mailbox in list.mailboxes {
            let arg = if mailbox.id.is_empty() {
                mailbox.name.clone()
            } else {
                mailbox.id
            };
            let name = if mailbox.name.is_empty() {
                arg.clone()
            } else {
                mailbox.name
            };
            if seen.insert(arg.clone()) {
                targets.push(Target { arg, name });
            }
        }
    } else {
        for name in requested {
            if seen.insert(name.clone()) {
                targets.push(Target {
                    arg: name.clone(),
                    name: name.clone(),
                });
            }
        }
    }

    Ok(targets)
}
