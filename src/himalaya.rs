//! Thin wrapper around the Himalaya CLI v3 JSON commands.
//!
//! Only the commands needed for a one-way sync are wrapped:
//! `mailbox list`, `envelope list` and `message read --raw`.

use std::{
    ffi::OsString,
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;

/// A client invoking the Himalaya CLI.
#[derive(Clone, Debug)]
pub struct Himalaya {
    executable: OsString,
    config: Option<PathBuf>,
    account: Option<String>,
}

/// One envelope from `himalaya envelope list --json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    /// Backend-specific message identifier.
    pub id: String,
    /// Normalized RFC 5322 Message-ID, without angle brackets.
    #[serde(default)]
    pub message_id: Option<String>,
    /// Flags attached to the message.
    #[serde(default)]
    pub flags: Vec<Flag>,
}

/// A flag as exposed by Himalaya CLI v3.
#[derive(Clone, Debug, Deserialize)]
pub struct Flag {
    /// Backend spelling, for example `\Seen`.
    #[serde(default)]
    pub raw: String,
    /// IANA keyword, for example `seen`, or `null` for custom keywords.
    #[serde(default)]
    pub iana: Option<String>,
}

/// A mailbox from `himalaya mailbox list --json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mailbox {
    /// Identifier accepted by `--mailbox`.
    #[serde(default)]
    pub id: String,
    /// Human-readable mailbox name.
    #[serde(default)]
    pub name: String,
    /// Optional special-use role.
    #[serde(default)]
    pub role: Option<String>,
}

/// A non-fatal item error reported by Himalaya.
#[derive(Clone, Debug, Deserialize)]
pub struct ItemError {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: String,
}

impl std::fmt::Display for ItemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.id, &self.code) {
            (Some(id), Some(code)) => write!(f, "{id} ({code}): {}", self.error),
            (Some(id), None) => write!(f, "{id}: {}", self.error),
            (None, Some(code)) => write!(f, "({code}): {}", self.error),
            (None, None) => write!(f, "{}", self.error),
        }
    }
}

/// Output of `himalaya mailbox list --json`.
#[derive(Clone, Debug, Deserialize)]
pub struct MailboxList {
    #[serde(default)]
    pub mailboxes: Vec<Mailbox>,
    #[serde(default)]
    pub errors: Vec<ItemError>,
}

/// One page of `himalaya envelope list --json`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvelopePage {
    #[serde(default)]
    pub envelopes: Vec<Envelope>,
    #[serde(default)]
    pub next_page: Option<String>,
    #[serde(default)]
    pub errors: Vec<ItemError>,
}

impl Himalaya {
    /// Builds a client for `executable`, defaulting to `himalaya`.
    pub fn new(executable: impl Into<OsString>) -> Self {
        Self {
            executable: executable.into(),
            config: None,
            account: None,
        }
    }

    /// Passes `--config` to every Himalaya invocation.
    pub fn with_config(mut self, config: Option<PathBuf>) -> Self {
        self.config = config;
        self
    }

    /// Passes `--account` to every Himalaya invocation.
    pub fn with_account(mut self, account: Option<String>) -> Self {
        self.account = account;
        self
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.executable);
        cmd.arg("--log-level").arg("off").arg("--json");
        if let Some(config) = &self.config {
            cmd.arg("--config").arg(config);
        }
        if let Some(account) = &self.account {
            cmd.arg("--account").arg(account);
        }
        cmd.stdin(Stdio::null());
        cmd
    }

    /// Lists all mailboxes of the active account.
    pub fn list_mailboxes(&self) -> Result<MailboxList> {
        let value = self.run_json(&[OsString::from("mailbox"), OsString::from("list")])?;
        serde_json::from_value(value).context("invalid JSON output from `himalaya mailbox list`")
    }

    /// Lists one page of envelopes from `mailbox`.
    pub fn list_envelopes_page(
        &self,
        mailbox: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> Result<EnvelopePage> {
        let mut args = vec![
            OsString::from("envelope"),
            OsString::from("list"),
            OsString::from(format!("--mailbox={mailbox}")),
            OsString::from("--page-size"),
            OsString::from(page_size.to_string()),
        ];
        if let Some(token) = page_token {
            args.push(OsString::from("--page-token"));
            args.push(OsString::from(token));
        }

        let value = self
            .run_json(&args)
            .with_context(|| format!("cannot list envelopes of mailbox `{mailbox}`"))?;
        serde_json::from_value(value).context("invalid JSON output from `himalaya envelope list`")
    }

    /// Fetches the raw RFC 5322 bytes of one message.
    ///
    /// `--json --raw` returns the bytes as base64 and keeps errors
    /// machine-readable, unlike plain `--raw` whose error text is also
    /// written to stdout.
    pub fn read_raw(&self, mailbox: &str, message_id: &str) -> Result<Vec<u8>> {
        let args = vec![
            OsString::from("message"),
            OsString::from("read"),
            OsString::from(format!("--mailbox={mailbox}")),
            OsString::from("--raw"),
            OsString::from(message_id),
        ];
        let value = self
            .run_json(&args)
            .with_context(|| format!("cannot read message `{message_id}` from `{mailbox}`"))?;

        let encoded = value
            .get("data")
            .and_then(Value::as_str)
            .context("`himalaya message read --raw --json` returned no base64 `data` field")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .context("`himalaya message read --raw --json` returned invalid base64")?;

        if let Some(size) = value.get("size").and_then(Value::as_u64) {
            if size != bytes.len() as u64 {
                bail!(
                    "raw message size mismatch: Himalaya announced {size} bytes, decoded {}",
                    bytes.len()
                );
            }
        }

        Ok(bytes)
    }

    fn run_json(&self, args: &[OsString]) -> Result<Value> {
        let output = self
            .command()
            .args(args)
            .output()
            .with_context(|| format!("cannot execute `{}`", self.executable.to_string_lossy()))?;

        let stdout = output.stdout;
        let stderr = output.stderr;
        let parsed = if stdout.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            serde_json::from_slice::<Value>(&stdout).ok()
        };

        if let Some(value) = &parsed {
            if let Some(error) = value.get("error").and_then(Value::as_str) {
                let code = value.get("code").and_then(Value::as_str);
                match code {
                    Some(code) => bail!("Himalaya error ({code}): {error}"),
                    None => bail!("Himalaya error: {error}"),
                }
            }
        }

        let status = output.status;
        if status.success() {
            return parsed.context("Himalaya returned no JSON output");
        }

        // Exit code 3 is Himalaya's partial result: the output still holds
        // usable items beside its `errors` array.
        if status.code() == Some(3) {
            if let Some(value) = parsed {
                if value.get("envelopes").is_some() || value.get("mailboxes").is_some() {
                    return Ok(value);
                }
            }
        }

        let stdout_text = String::from_utf8_lossy(&stdout);
        let stderr_text = String::from_utf8_lossy(&stderr);
        let details = if !stderr_text.trim().is_empty() {
            stderr_text.trim().to_string()
        } else if !stdout_text.trim().is_empty() {
            stdout_text.trim().to_string()
        } else {
            "no output".to_string()
        };

        bail!(
            "Himalaya failed with status {}: {}",
            status.code().map_or_else(|| "signal".to_string(), |c| c.to_string()),
            details
        )
    }
}
