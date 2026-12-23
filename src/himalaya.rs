//! Thin wrapper around the Himalaya CLI v3 JSON commands.
//!
//! Only the commands needed for a one-way sync are wrapped:
//! `mailbox list`, `envelope list` and `message read --raw`.
//!
//! The sync itself runs commands through `himalaya repl`, a single
//! long-lived process that keeps the account's client connection open.
//! Spawning a new CLI process per message (and reconnecting to the mail
//! server every time) is orders of magnitude slower.

use std::{
    ffi::OsString,
    io::{BufRead, BufReader, BufWriter, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;

/// A configured Himalaya CLI invocation.
#[derive(Clone, Debug)]
pub struct Himalaya {
    executable: OsString,
    config: Option<PathBuf>,
    account: Option<String>,
}

/// A long-lived `himalaya repl` session.
///
/// The account's clients are connected once when the session starts, so
/// consecutive `envelope list` / `message read` commands reuse the same
/// server connection instead of paying process startup, TLS handshake and
/// login for every message.
pub struct HimalayaSession {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

/// Commands the sync needs, shared by one-shot and session clients.
pub trait HimalayaClient {
    /// Lists all mailboxes of the active account.
    fn list_mailboxes(&mut self) -> Result<MailboxList>;

    /// Lists one page of envelopes from `mailbox`.
    fn list_envelopes_page(
        &mut self,
        mailbox: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> Result<EnvelopePage>;

    /// Fetches the raw RFC 5322 bytes of one message.
    fn read_raw(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<u8>>;

    /// Deletes messages from `mailbox` (`message delete`, trash first).
    fn delete_messages(&mut self, mailbox: &str, message_ids: &[String]) -> Result<DeleteResult>;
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

/// Output of `himalaya message delete --json`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DeleteResult {
    /// How many messages were acted on.
    #[serde(default)]
    pub count: usize,
    /// The ids acted on, errored ids left out.
    #[serde(default)]
    pub ids: Vec<String>,
    /// Per-message failures.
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

    /// Starts one persistent `himalaya repl` session over the account.
    pub fn start_session(&self) -> Result<HimalayaSession> {
        let mut cmd = self.command();
        cmd.arg("repl")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "cannot execute `{} repl`",
                self.executable.to_string_lossy()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .context("cannot open stdin of `himalaya repl`")?;
        let stdout = child
            .stdout
            .take()
            .context("cannot open stdout of `himalaya repl`")?;
        Ok(HimalayaSession {
            child,
            stdin: BufWriter::new(stdin),
            stdout: BufReader::new(stdout),
        })
    }

    /// Lists all mailboxes of the active account (one-shot invocation).
    pub fn list_mailboxes(&self) -> Result<MailboxList> {
        let value = self.run_json(&[OsString::from("mailbox"), OsString::from("list")])?;
        serde_json::from_value(value).context("invalid JSON output from `himalaya mailbox list`")
    }

    /// Lists one page of envelopes from `mailbox` (one-shot invocation).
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
        parse_envelope_page(value)
    }

    /// Fetches the raw RFC 5322 bytes of one message (one-shot invocation).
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
        decode_raw_message(value)
    }

    /// Deletes messages from `mailbox` (one-shot invocation).
    pub fn delete_messages(&self, mailbox: &str, message_ids: &[String]) -> Result<DeleteResult> {
        if message_ids.is_empty() {
            return Ok(DeleteResult::default());
        }
        let mut args = vec![
            OsString::from("message"),
            OsString::from("delete"),
            OsString::from(format!("--mailbox={mailbox}")),
        ];
        args.extend(message_ids.iter().cloned().map(OsString::from));
        let value = self
            .run_json(&args)
            .with_context(|| format!("cannot delete messages from `{mailbox}`"))?;
        parse_delete_result(value)
    }

    fn run_json(&self, args: &[OsString]) -> Result<Value> {
        let output =
            self.command().args(args).output().with_context(|| {
                format!("cannot execute `{}`", self.executable.to_string_lossy())
            })?;

        let stdout = output.stdout;
        let stderr = output.stderr;
        let parsed = if stdout.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            serde_json::from_slice::<Value>(&stdout).ok()
        };

        if let Some(value) = &parsed {
            check_error_value(value)?;
        }

        let status = output.status;
        if status.success() {
            return parsed.context("Himalaya returned no JSON output");
        }

        // Exit code 3 is Himalaya's partial result: the output still holds
        // usable items beside its `errors` array.
        if status.code() == Some(3) {
            if let Some(value) = parsed {
                if value.is_object() {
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
            status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string()),
            details
        )
    }
}

impl HimalayaClient for Himalaya {
    fn list_mailboxes(&mut self) -> Result<MailboxList> {
        Himalaya::list_mailboxes(self)
    }

    fn list_envelopes_page(
        &mut self,
        mailbox: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> Result<EnvelopePage> {
        Himalaya::list_envelopes_page(self, mailbox, page_size, page_token)
    }

    fn read_raw(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<u8>> {
        Himalaya::read_raw(self, mailbox, message_id)
    }

    fn delete_messages(&mut self, mailbox: &str, message_ids: &[String]) -> Result<DeleteResult> {
        Himalaya::delete_messages(self, mailbox, message_ids)
    }
}

impl HimalayaSession {
    /// Sends one command line to the REPL and reads its JSON answer.
    fn request(&mut self, line: &str) -> Result<Value> {
        if line.contains(['\n', '\r']) {
            bail!("cannot send a multi-line command to Himalaya REPL");
        }

        writeln!(self.stdin, "{line}")
            .with_context(|| format!("cannot write to `himalaya repl`: {line}"))?;
        self.stdin.flush()?;

        loop {
            let mut answer = Vec::new();
            let read = self
                .stdout
                .read_until(b'\n', &mut answer)
                .context("cannot read from `himalaya repl`")?;
            if read == 0 {
                let status = self
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "still running".to_string());
                bail!("`himalaya repl` closed unexpectedly ({status})");
            }
            if answer.iter().all(u8::is_ascii_whitespace) {
                continue;
            }

            let value: Value = serde_json::from_slice(&answer).with_context(|| {
                format!(
                    "invalid JSON from `himalaya repl`: {}",
                    String::from_utf8_lossy(&answer).trim()
                )
            })?;

            // Events precede the result and carry an `event` field at the
            // root, which a result never does.
            if value.get("event").is_some() && value.get("error").is_none() {
                continue;
            }

            check_error_value(&value)?;
            return Ok(value);
        }
    }

    fn list_mailboxes(&mut self) -> Result<MailboxList> {
        let value = self.request("mailbox list")?;
        serde_json::from_value(value).context("invalid JSON output from `himalaya mailbox list`")
    }

    fn list_envelopes_page(
        &mut self,
        mailbox: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> Result<EnvelopePage> {
        let mut line = format!(
            "envelope list --mailbox {} --page-size {page_size}",
            shell_quote(mailbox)?
        );
        if let Some(token) = page_token {
            line.push_str(" --page-token ");
            line.push_str(&shell_quote(token)?);
        }
        let value = self
            .request(&line)
            .with_context(|| format!("cannot list envelopes of mailbox `{mailbox}`"))?;
        parse_envelope_page(value)
    }

    fn read_raw(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<u8>> {
        let line = format!(
            "message read --mailbox {} --raw {}",
            shell_quote(mailbox)?,
            shell_quote(message_id)?
        );
        let value = self
            .request(&line)
            .with_context(|| format!("cannot read message `{message_id}` from `{mailbox}`"))?;
        decode_raw_message(value)
    }

    fn delete_messages(&mut self, mailbox: &str, message_ids: &[String]) -> Result<DeleteResult> {
        if message_ids.is_empty() {
            return Ok(DeleteResult::default());
        }
        let mut line = format!("message delete --mailbox {}", shell_quote(mailbox)?);
        for message_id in message_ids {
            line.push(' ');
            line.push_str(&shell_quote(message_id)?);
        }
        let value = self
            .request(&line)
            .with_context(|| format!("cannot delete messages from `{mailbox}`"))?;
        parse_delete_result(value)
    }
}

impl HimalayaClient for HimalayaSession {
    fn list_mailboxes(&mut self) -> Result<MailboxList> {
        HimalayaSession::list_mailboxes(self)
    }

    fn list_envelopes_page(
        &mut self,
        mailbox: &str,
        page_size: u32,
        page_token: Option<&str>,
    ) -> Result<EnvelopePage> {
        HimalayaSession::list_envelopes_page(self, mailbox, page_size, page_token)
    }

    fn read_raw(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<u8>> {
        HimalayaSession::read_raw(self, mailbox, message_id)
    }

    fn delete_messages(&mut self, mailbox: &str, message_ids: &[String]) -> Result<DeleteResult> {
        HimalayaSession::delete_messages(self, mailbox, message_ids)
    }
}

impl Drop for HimalayaSession {
    fn drop(&mut self) {
        // EOF or `quit` lets the REPL drop its clients and close the
        // connection cleanly; kill is a last-resort guard.
        let _ = writeln!(self.stdin, "quit");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_envelope_page(value: Value) -> Result<EnvelopePage> {
    serde_json::from_value(value).context("invalid JSON output from `himalaya envelope list`")
}

fn parse_delete_result(value: Value) -> Result<DeleteResult> {
    serde_json::from_value(value).context("invalid JSON output from `himalaya message delete`")
}

fn decode_raw_message(value: Value) -> Result<Vec<u8>> {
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

fn check_error_value(value: &Value) -> Result<()> {
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        let code = value.get("code").and_then(Value::as_str);
        match code {
            Some(code) => bail!("Himalaya error ({code}): {error}"),
            None => bail!("Himalaya error: {error}"),
        }
    }
    Ok(())
}

/// Quotes one argument for the shell-like line parser of Himalaya REPL.
fn shell_quote(value: &str) -> Result<String> {
    if value.contains(['\n', '\r']) {
        bail!("cannot pass a mailbox or message id containing a newline to Himalaya REPL");
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    Ok(quoted)
}
