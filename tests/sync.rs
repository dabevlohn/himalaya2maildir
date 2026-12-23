use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use base64::Engine;
use tempfile::tempdir;

const M1: &str = "From: Alice <alice@example.org>\r\nTo: Bob <bob@example.org>\r\nSubject: One\r\nMessage-ID: <one@example.org>\r\n\r\nFirst body.\r\n";
const M2: &str = "From: Carol <carol@example.org>\r\nTo: Bob <bob@example.org>\r\nSubject: Two\r\nMessage-ID: <two@example.org>\r\n\r\nSecond body.\r\n";
const M3: &str = "From: Bob <bob@example.org>\r\nTo: Alice <alice@example.org>\r\nSubject: Three\r\nMessage-ID: <three@example.org>\r\nIn-Reply-To: <one@example.org>\r\n\r\nReply body.\r\n";
const M4: &str = "From: Dave <dave@example.org>\r\nTo: Bob <bob@example.org>\r\nSubject: No Message-ID\r\n\r\nBody without id.\r\n";

fn raw_response(raw: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    format!(
        r#"{{"data":"{encoded}","size":{},"mime":"message/rfc822"}}"#,
        raw.len()
    )
}

fn write_fake_himalaya(dir: &Path, inbox_two_flags: &str) -> PathBuf {
    let path = dir.join(format!("fake-himalaya-{}", inbox_two_flags.len()));
    let script = format!(
        r#"#!/bin/sh
if [ -n "$FAKE_LOG" ]; then
  printf '%s\n' "$*" >> "$FAKE_LOG"
fi
case "$*" in
  *" repl")
    while IFS= read -r line; do
      if [ -n "$FAKE_LOG" ]; then
        printf '%s\n' "$line" >> "$FAKE_LOG"
      fi
      case "$line" in
        *"mailbox list"*)
          printf '%s\n' '{{"mailboxes":[{{"id":"INBOX","name":"INBOX","role":"inbox"}},{{"id":"Sent","name":"Sent","role":"sent"}}],"errors":[]}}'
          ;;
        *"envelope list"*)
          case "$line" in
            *INBOX*)
              case "$line" in
                *page-token*2*)
                  printf '%s\n' '{{"envelopes":[{{"id":"m1","messageId":"one@example.org","flags":[{{"raw":"\\Seen","iana":"seen"}},{{"raw":"\\Flagged","iana":"flagged"}}]}}],"nextPage":null,"errors":[]}}'
                  ;;
                *)
                  printf '%s\n' '{{"envelopes":[{{"id":"m2","messageId":"two@example.org","flags":{inbox_two_flags}}}],"nextPage":"2","errors":[]}}'
                  ;;
              esac
              ;;
            *Sent*)
              printf '%s\n' '{{"envelopes":[{{"id":"m3","messageId":"three@example.org","flags":[{{"raw":"\\Seen","iana":"seen"}},{{"raw":"\\Answered","iana":"answered"}}]}},{{"id":"m4","messageId":null,"flags":[]}}],"nextPage":null,"errors":[]}}'
              ;;
          esac
          ;;
        *"message read"*)
          case "$line" in
            *m1*) printf '%s\n' '{m1}' ;;
            *m2*) printf '%s\n' '{m2}' ;;
            *m3*) printf '%s\n' '{m3}' ;;
            *m4*) printf '%s\n' '{m4}' ;;
            *) echo "unexpected message read: $line" >&2; exit 1 ;;
          esac
          ;;
        *"message delete"*)
          case "$line" in
            *m1*m2*|*m2*m1*|*m2*m3*|*m3*m2*|*m1*m3*|*m3*m1*)
              echo "unexpected mixed delete: $line" >&2; exit 1
              ;;
            *m1*) printf '%s\n' '{{"action":"moved-to-trash","count":1,"ids":["m1"],"queued":false,"errors":[]}}' ;;
            *m3*) printf '%s\n' '{{"action":"moved-to-trash","count":1,"ids":["m3"],"queued":false,"errors":[]}}' ;;
            *) echo "unexpected message delete: $line" >&2; exit 1 ;;
          esac
          ;;
        *"quit"*|*"exit"*) exit 0 ;;
        *)
          echo "unexpected repl line: $line" >&2
          exit 1
          ;;
      esac
    done
    ;;
  *)
    echo "unexpected invocation: $*" >&2
    exit 1
    ;;
esac
"#,
        m1 = raw_response(M1),
        m2 = raw_response(M2),
        m3 = raw_response(M3),
        m4 = raw_response(M4),
    );

    fs::write(&path, script).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

fn run(dest: &Path, script: &Path, log: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_himalaya-maildir"))
        .arg("--himalaya")
        .arg(script)
        .env("FAKE_LOG", log)
        .args(extra)
        .arg(dest)
        .output()
        .unwrap()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for subdir in ["cur", "new"] {
        let subdir = dir.join(subdir);
        if let Ok(entries) = fs::read_dir(subdir) {
            for entry in entries {
                files.push(entry.unwrap().path());
            }
        }
    }
    files.sort();
    files
}

#[test]
fn syncs_pages_flags_and_deduplicates() {
    let tmp = tempdir().unwrap();
    let script = write_fake_himalaya(tmp.path(), "[]");
    let log = tmp.path().join("calls.log");
    let dest = tmp.path().join("mail");

    let output = run(&dest, &script, &log, &[]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let inbox_files = files_in(&dest.join("INBOX"));
    assert_eq!(inbox_files.len(), 2);
    assert_eq!(
        inbox_files
            .iter()
            .filter(|path| path.parent().unwrap().ends_with("new"))
            .count(),
        1
    );
    let seen = inbox_files
        .iter()
        .find(|path| path.to_string_lossy().ends_with(":2,FS"))
        .expect("seen+flagged message in cur");
    assert_eq!(fs::read(seen).unwrap(), M1.as_bytes());
    let unseen = inbox_files
        .iter()
        .find(|path| path.parent().unwrap().ends_with("new"))
        .unwrap();
    assert!(!unseen
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains(":2,"));
    assert_eq!(fs::read(unseen).unwrap(), M2.as_bytes());

    let sent_files = files_in(&dest.join("Sent"));
    assert_eq!(sent_files.len(), 2);
    let replied = sent_files
        .iter()
        .find(|path| path.to_string_lossy().ends_with(":2,RS"))
        .expect("seen+answered message in cur");
    assert_eq!(fs::read(replied).unwrap(), M3.as_bytes());
    let no_id = sent_files
        .iter()
        .find(|path| path.parent().unwrap().ends_with("new"))
        .unwrap();
    assert_eq!(fs::read(no_id).unwrap(), M4.as_bytes());

    // Second run: no file is duplicated. Messages with a Message-ID are
    // skipped before fetching; the message without one is only hashed.
    fs::write(&log, "").unwrap();
    let output = run(&dest, &script, &log, &[]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("0 fetched"), "{stdout}");
    assert_eq!(files_in(&dest.join("INBOX")).len(), 2);
    assert_eq!(files_in(&dest.join("Sent")).len(), 2);
    let calls = fs::read_to_string(&log).unwrap();
    let repl_invocations = calls.lines().filter(|line| line.ends_with(" repl")).count();
    assert_eq!(repl_invocations, 1, "{calls}");
    let reads: Vec<_> = calls
        .lines()
        .filter(|line| line.contains("message read"))
        .collect();
    assert_eq!(reads.len(), 1, "{calls}");
    assert!(reads[0].contains("m4"), "{calls}");
}

#[test]
fn updates_flags_on_existing_messages() {
    let tmp = tempdir().unwrap();
    let script = write_fake_himalaya(tmp.path(), "[]");
    let log = tmp.path().join("calls.log");
    let dest = tmp.path().join("mail");

    assert!(run(&dest, &script, &log, &[]).status.success());
    let before = files_in(&dest.join("INBOX"));
    let unseen = before
        .iter()
        .find(|path| path.parent().unwrap().ends_with("new"))
        .unwrap()
        .clone();

    // Same mailbox, but the second message is now seen on the server.
    let script = write_fake_himalaya(tmp.path(), r#"[{"raw":"\\Seen","iana":"seen"}]"#);
    let output = run(&dest, &script, &log, &[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 flags updated"), "{stdout}");

    assert!(!unseen.exists());
    let after = files_in(&dest.join("INBOX"));
    assert_eq!(after.len(), 2);
    assert!(after
        .iter()
        .all(|path| path.parent().unwrap().ends_with("cur")));
    assert!(after
        .iter()
        .any(|path| path.to_string_lossy().ends_with(":2,S")));
    assert!(after
        .iter()
        .any(|path| path.to_string_lossy().ends_with(":2,FS")));
}

#[test]
fn dry_run_does_not_touch_destination() {
    let tmp = tempdir().unwrap();
    let script = write_fake_himalaya(tmp.path(), "[]");
    let log = tmp.path().join("calls.log");
    let dest = tmp.path().join("would-be-mail");

    let output = run(&dest, &script, &log, &["--dry-run"]);
    assert!(output.status.success());
    assert!(!dest.exists());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("4 would fetch"), "{stdout}");
}

#[test]
fn delete_read_removes_only_seen_messages_after_storing() {
    let tmp = tempdir().unwrap();
    let script = write_fake_himalaya(tmp.path(), "[]");
    let log = tmp.path().join("calls.log");
    let dest = tmp.path().join("mail");

    let output = run(&dest, &script, &log, &["--delete-read"]);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("4 fetched, 0 flags updated, 2 deleted"),
        "{stdout}"
    );

    // All messages are still stored locally.
    assert_eq!(files_in(&dest.join("INBOX")).len(), 2);
    assert_eq!(files_in(&dest.join("Sent")).len(), 2);

    let calls = fs::read_to_string(&log).unwrap();
    let deletes: Vec<_> = calls
        .lines()
        .filter(|line| line.contains("message delete"))
        .collect();
    assert_eq!(deletes.len(), 2, "{calls}");
    assert!(
        deletes
            .iter()
            .any(|line| line.contains("m1") && !line.contains("m2")),
        "{calls}"
    );
    assert!(
        deletes
            .iter()
            .any(|line| line.contains("m3") && !line.contains("m4")),
        "{calls}"
    );
    assert!(
        !calls.contains("message delete --mailbox INBOX 'm2'"),
        "{calls}"
    );

    // Deletions are deferred until every page of the mailbox has been listed.
    let second_page_pos = calls.find("--page-token '2'").unwrap();
    let inbox_delete_pos = calls.find("message delete --mailbox 'INBOX' 'm1'").unwrap();
    assert!(inbox_delete_pos > second_page_pos, "{calls}");
}

#[test]
fn dry_run_delete_read_does_not_delete() {
    let tmp = tempdir().unwrap();
    let script = write_fake_himalaya(tmp.path(), "[]");
    let log = tmp.path().join("calls.log");
    let dest = tmp.path().join("would-be-mail");

    let output = run(&dest, &script, &log, &["--dry-run", "--delete-read"]);
    assert!(output.status.success());
    assert!(!dest.exists());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("4 would fetch"), "{stdout}");
    assert!(stdout.contains("2 would delete"), "{stdout}");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("message delete"), "{calls}");
}
