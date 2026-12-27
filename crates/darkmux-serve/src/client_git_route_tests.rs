use super::*;

#[test]
fn askpass_answers_only_github_prompts() {
    assert_eq!(askpass_answer("Username for 'https://github.com': ", "t0k"), Some("x-access-token".into()));
    assert_eq!(askpass_answer("Password for 'https://x-access-token@github.com': ", "t0k"), Some("t0k".into()));
    for other in [
        "Password for 'https://x-access-token@gitlab.com': ",
        "Password for 'https://github.com.evil.example': ",
        "Password for 'http://github.com': ",
        "Password for 'https://evil.example/github.com': ",
        "Passphrase for key '/Users/me/.ssh/id_ed25519': ",
        "",
    ] {
        assert_eq!(askpass_answer(other, "t0k"), None, "{other}");
    }
    assert_eq!(askpass_answer("Password for 'https://github.com': ", ""), None, "no token, no answer");
}

#[test]
fn a_token_never_shows_in_debug_or_in_git_text() {
    let t: GitToken = serde_json::from_value(serde_json::json!("ghs_abc123")).unwrap();
    assert!(!format!("{t:?}").contains("ghs_abc123"));
    assert_eq!(scrub("fatal: https://x:ghs_abc123@github.com", Some(&t)), "fatal: https://x:<token>@github.com");
}

#[test]
fn a_commit_id_is_7_to_40_lowercase_hex() {
    assert!(valid_commit("abcdef0"));
    assert!(valid_commit(&"a".repeat(40)));
    for bad in ["abc", "--hard", "ABCDEF0", "HEAD~1", &"a".repeat(41)] {
        assert!(!valid_commit(bad), "{bad}");
    }
}

fn net(stderr: &str) -> crate::client_workspace::NetOutput {
    use std::os::unix::process::ExitStatusExt;
    crate::client_workspace::NetOutput { status: std::process::ExitStatus::from_raw(128 << 8), stdout: String::new(), stderr: stderr.to_string() }
}

#[test]
fn an_authentication_failure_is_told_apart_from_other_failures() {
    for err in [
        "remote: Invalid username or password.\nfatal: Authentication failed for 'https://github.com/o/r.git/'",
        "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
        "fatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403",
    ] {
        assert!(auth_failed(&net(err)), "{err}");
    }
    for err in ["fatal: unable to access 'https://github.com/o/r.git/': Could not resolve host: github.com", "error: failed to push some refs"] {
        assert!(!auth_failed(&net(err)), "{err}");
    }
}

#[test]
fn git_with_nothing_on_stderr_still_says_how_it_exited() {
    let said = why(&net(""), None);
    assert!(said.starts_with("git exited with"), "{said}");
    let t: GitToken = serde_json::from_value(serde_json::json!("ghs_t0k")).unwrap();
    let said = why(&net("fatal: https://x:ghs_t0k@github.com refused\n\n"), Some(&t));
    assert!(said.contains("refused") && !said.contains("ghs_t0k"), "{said}");
}

#[test]
fn askpass_writes_the_answer_or_fails() {
    let mut out = Vec::new();
    let code = askpass_reply(Some("Password for 'https://x-access-token@github.com': ".into()), Some("t0k".into()), &mut out);
    assert_eq!(code, std::process::ExitCode::SUCCESS);
    assert_eq!(String::from_utf8(out).unwrap(), "t0k\n");
    let mut out = Vec::new();
    assert_eq!(askpass_reply(Some("Password for 'https://gitlab.com': ".into()), Some("t0k".into()), &mut out), std::process::ExitCode::FAILURE);
    assert!(out.is_empty(), "nothing for another host");
    assert_eq!(askpass_reply(None, None, &mut Vec::new()), std::process::ExitCode::FAILURE);
    assert_eq!(askpass_answer("Token for 'https://github.com': ", "t0k"), None, "only the username and password prompts");
    assert_eq!(askpass_answer("Password for https://github.com", "t0k"), None, "no quoted address");
}

/// Lines git 2.50 wrote for a fetch of every branch, `mux/a` among them.
#[test]
fn a_fetch_names_the_branches_the_remote_still_has() {
    let (id, url) = ("a".repeat(40), "https://github.com/o/r");
    let fetched = format!("{id}\t\tbranch 'main' of {url}\n{id}\tnot-for-merge\tbranch 'mux/a' of {url}\n{id}\tnot-for-merge\ttag 'mux/t' of {url}\n");
    assert!(!lists_other_branches_only(&fetched, "mux/a"));
    assert!(!lists_other_branches_only(&fetched, "main"));
    for gone in ["mux/ab", "mux", "a", "mux/t"] {
        assert!(lists_other_branches_only(&fetched, gone), "{gone}");
    }
    assert!(!lists_other_branches_only("", "mux/a"), "nothing listed says nothing");
}

#[test]
fn a_branch_is_gone_only_as_it_was_last_sent() {
    use crate::client_workspace::OnRemote::{Gone, There};
    let id = |c: &str| Some(c.repeat(40));
    let at = |c: &str, on| id(c).map(|i| (i, on));
    assert_eq!(sent_and_gone(None, None), (None, false), "never sent");
    assert_eq!(sent_and_gone(id("a"), None), (id("a"), false));
    assert_eq!(sent_and_gone(id("a"), at("a", There)), (id("a"), false));
    assert_eq!(sent_and_gone(id("a"), at("a", Gone)), (id("a"), true));
    assert_eq!(sent_and_gone(id("b"), at("a", Gone)), (id("b"), false), "sent again since");
    assert_eq!(sent_and_gone(None, at("a", There)), (id("a"), true), "pruned");
}

// ─── A push that failed (#3719) ──────────────────────────────────────────

/// `git push --porcelain`'s one line for the ref, as every git from 2.20 to 2.50 writes it (untranslated).
fn pushed(summary: &str, stderr: &str) -> crate::client_workspace::NetOutput {
    let stdout = format!("To https://github.com/o/r.git\n!\tHEAD:refs/heads/mux/fetch-first\t{summary}\nDone\n");
    crate::client_workspace::NetOutput { stdout, ..net(stderr) }
}

fn refusal(out: &crate::client_workspace::NetOutput) -> (String, String) {
    let t: GitToken = serde_json::from_value(serde_json::json!("ghs_t0k")).unwrap();
    let r = *push_refusal(out, Some(&t), "mux/fetch-first", "github.com/o/r");
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let bytes = rt.block_on(axum::body::to_bytes(r.into_body(), 1 << 20)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    (v["code"].as_str().unwrap().to_string(), v["error"].as_str().unwrap().to_string())
}

#[test]
fn only_a_branch_that_moved_is_remote_moved() {
    for moved in ["[rejected] (fetch first)", "[rejected] (non-fast-forward)"] {
        let (code, said) = refusal(&pushed(moved, "error: failed to push some refs to 'https://github.com/o/r.git'"));
        assert_eq!(code, "remote_moved", "{moved}");
        assert!(said.contains("new_task") && said.contains("by hand"), "what really helps: {said}");
    }
    // Another push landed between this one's look and its write; the remote names both ids, or a branch made meanwhile.
    let (old, new) = ("a".repeat(40), "b".repeat(40));
    for raced in [
        format!("cannot lock ref 'refs/heads/mux/fetch-first': is at {new} but expected {old}"),
        "cannot lock ref 'refs/heads/mux/fetch-first': reference already exists".to_string(),
    ] {
        assert_eq!(refusal(&pushed(&format!("[remote rejected] ({raced})"), "")).0, "remote_moved", "{raced}");
        // git's own server says it only beside the ref's line.
        let beside = format!("remote: error: {raced}        \n");
        assert_eq!(refusal(&pushed("[remote rejected] (failed to update ref)", &beside)).0, "remote_moved", "{raced}");
        assert_eq!(refusal(&pushed("[remote rejected] (pre-receive hook declined)", &beside)).0, "push_failed", "a hook's words");
    }
    for other in ["failed to update ref", "cannot lock ref 'refs/heads/mux/fetch-first': reference is missing but expected aaaa"] {
        assert_eq!(refusal(&pushed(&format!("[remote rejected] ({other})"), "")).0, "push_failed", "{other}");
    }
    // Untrusted: the remote's own words, whatever they are, never make it a branch that moved.
    for declined in [
        "[remote rejected] (push declined due to repository rule violations)",
        "[remote rejected] (protected branch hook declined)",
        "[remote rejected] (pre-receive hook declined)",
        "[remote rejected] (fetch first)",
        "[remote rejected] (x) [rejected] (non-fast-forward)",
        "[remote failure] (remote failed to report status)",
        "[rejected] (stale info)",
        "[rejected] (atomic push failed)",
    ] {
        assert_eq!(refusal(&pushed(declined, "")).0, "push_failed", "{declined}");
    }
}

/// GitHub's shape for a ruleset: the reason on the ref's line is generic, the rule itself is in the `remote:` lines.
#[test]
fn a_declined_push_says_why_in_the_remotes_words() {
    let stderr = "remote: error: GH013: Repository rule violations found for refs/heads/mux/fetch-first.        \n\
                  remote: \nremote: - GITHUB PUSH PROTECTION\nremote:   - Push cannot contain secrets\n\
                  remote: Resolving deltas:   0% (0/3)\rremote: Resolving deltas: 100% (3/3)\n\
                  To https://github.com/o/r.git\nerror: failed to push some refs to 'https://github.com/o/r.git'\n";
    let (code, said) = refusal(&pushed("[remote rejected] (push declined due to repository rule violations)", stderr));
    assert_eq!(code, "push_failed");
    for part in ["github.com/o/r declined it", "push declined due to repository rule violations", "GH013", "Push cannot contain secrets"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(!said.contains("by hand") && !said.contains("Resolving deltas"), "{said}");
}

/// A hook that mentions a sign-in is no failed sign-in: the push reached the remote.
#[test]
fn a_declined_push_is_never_a_failed_sign_in() {
    let (code, _) = refusal(&pushed("[remote rejected] (pre-receive hook declined)", "remote: Authentication failed for the release bot"));
    assert_eq!(code, "push_failed");
    let out = net("fatal: Authentication failed for 'https://github.com/o/r.git/'");
    assert_eq!(refusal(&out).0, "auth_failed");
}

#[test]
fn a_remotes_words_are_bounded_and_carry_no_control_character_or_credential() {
    let stderr = format!(
        "remote: \u{1b}]0;title\u{7}see https://bob:hunter2@example.com/x and https://ghs_other@github.com/o/r, ghs_t0k \u{202e}\nremote: {}\n",
        "long ".repeat(5000)
    );
    let (_, said) = refusal(&pushed("[remote rejected] (no\u{1b}[2J)", &stderr));
    assert!(said.chars().count() <= MAX_TOLD + 100, "{}", said.chars().count());
    assert!(!said.chars().any(|c| c.is_control() || c == '\u{202e}'), "{said:?}");
    for secret in ["hunter2", "bob", "ghs_other", "ghs_t0k"] {
        assert!(!said.contains(secret), "{secret}: {said}");
    }
    assert!(said.contains("example.com/x") && said.contains("github.com/o/r"), "the address stays: {said}");
    let failed = why(&net(&format!("fatal: {}", "x".repeat(50_000))), None);
    assert!(failed.chars().count() <= MAX_TOLD, "every failure is bounded");
}
