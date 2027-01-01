use super::*;
use crate::lab::submit::tests::{bench, bench_with, git, Bench};
use crate::lab::submit::Stated;
use serde_json::json;

const FINDER: &[u8] = b"\0\0\0\x01Bud1\0\0\x10\0";

fn submit(b: &Bench, runs: &[String]) -> std::result::Result<Vec<String>, String> {
    let gathered = b.gather(&b.machine(Some(b.provenance())), runs, &Stated::default());
    gathered.map(|(built, _)| built.notes).map_err(|e| e.to_string())
}

fn refused(b: &Bench, run: String) -> String {
    submit(b, &[run]).expect_err("the run must be refused")
}

/// An ignore rule of the checkout alone, as a user's own global one is.
fn ignore(b: &Bench, rule: &str) {
    std::fs::write(b.fixture.join(".git/info/exclude"), rule).unwrap();
}

/// A run made now, with what its sandbox was given.
fn run_now(b: &Bench, name: &str, extra: Value) -> String {
    let run = b.run(name, "darkmux:m1", extra);
    let sandbox = Path::new(&run).join("sandbox");
    let _ = std::fs::remove_dir_all(&sandbox);
    b.clone_to(&sandbox);
    run
}

fn edit_record(run: &str, edit: impl FnOnce(&mut Value)) {
    let path = Path::new(run).join("manifest.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut m["fixture"]);
    std::fs::write(path, m.to_string()).unwrap();
}

#[test]
fn a_run_of_an_edited_checkout_is_refused_once_the_edit_is_undone() {
    let b = bench();
    let honest = run_now(&b, "honest", json!({}));
    let original = std::fs::read(b.fixture.join(".fixture.json")).unwrap();
    std::fs::write(b.fixture.join("hint.txt"), "the bug is on line 3").unwrap();
    let edited = run_now(&b, "edited", json!({}));
    std::fs::remove_file(b.fixture.join("hint.txt")).unwrap();
    std::fs::write(b.fixture.join(".fixture.json"), &original).unwrap();
    assert_eq!(submit(&b, std::slice::from_ref(&honest)).unwrap().iter().filter(|n| n.starts_with("honest: ")).count(), 1, "only its own summary line");

    let e = submit(&b, &[honest, edited]).unwrap_err();
    let short = &git(&b.fixture, &["rev-parse", "HEAD"])[..7];
    assert!(e.contains(&format!("edited: the files it started from are not the eval's at {short}")), "{e}");
    assert!(e.contains("another commit (name it with --commit <sha>)") && e.contains("clean clone"), "{e}");
    assert!(!e.contains("honest:") && !e.contains("submodules"), "{e}");
}

#[test]
fn a_run_that_recorded_no_hash_is_refused() {
    let b = bench();
    let run = run_now(&b, "old", json!({}));
    edit_record(&run, |f| f["baseline_hash"] = Value::Null);
    let e = refused(&b, run);
    assert!(e.contains("old: it recorded no hash of the files it started from"), "{e}");
}

/// An edit hidden from `git status` still shows: the commit is read from git, never from the checkout.
#[test]
fn an_edit_hidden_from_git_status_is_still_found() {
    let b = bench_with(&[("task.md", b"Fix it.")]);
    let _ = git(&b.fixture, &["update-index", "--skip-worktree", "task.md"]);
    std::fs::write(b.fixture.join("task.md"), "Fix it. The bug is on line 3.").unwrap();
    assert_eq!(git(&b.fixture, &["status", "--porcelain"]), "");
    let run = run_now(&b, "hidden", json!({}));
    assert!(refused(&b, run).contains("hidden: the files it started from are not the eval's"));
}

/// The operator's own checkout and index stay as they are.
#[test]
fn reading_another_commit_changes_nothing_in_the_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let _ = git(d, &["init", "-q"]);
    std::fs::write(d.join("a.txt"), "one").unwrap();
    let _ = git(d, &["add", "."]);
    let _ = git(d, &["commit", "-qm", "one"]);
    let first = git(d, &["rev-parse", "HEAD"]);
    std::fs::write(d.join("a.txt"), "two").unwrap();
    let _ = git(d, &["commit", "-qam", "two"]);
    let copy = CommitCopy::of(d, &first, "eval").unwrap();
    assert_eq!(std::fs::read_to_string(copy.dir.join("a.txt")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "two");
    assert_eq!(git(d, &["status", "--porcelain"]), "");
    assert!(CommitCopy::of(d, "no-such-commit", "eval").err().unwrap().to_string().contains("reading the fixture's commit from git"));
}

#[test]
fn an_ignored_file_the_model_could_read_is_refused_by_name() {
    let b = bench();
    ignore(&b, "*.log\n");
    std::fs::write(b.fixture.join("notes.log"), "the bug is on line 3").unwrap();
    let run = run_now(&b, "logged", json!({}));
    let e = refused(&b, run.clone());
    assert!(e.contains("logged: the fixture folder also held files that git ignores (notes.log)"), "{e}");
    assert!(e.contains("Move them out of the folder, then run it again"), "{e}");
    let both = submit(&b, &[run.clone(), run_now(&b, "second", json!({}))]).unwrap_err();
    assert!(both.contains("logged: ") && both.contains("second: "), "one run's check leaves nothing for the next: {both}");
    std::fs::remove_file(b.fixture.join("notes.log")).unwrap();
    assert!(refused(&b, run).contains("files that git ignores (a log, a build, a .env)"), "gone since: the cause is still named");
}

#[test]
fn the_finders_own_files_do_not_refuse_an_honest_run() {
    let b = bench();
    ignore(&b, ".DS_Store\n");
    std::fs::write(b.fixture.join(".DS_Store"), FINDER).unwrap();
    let run = run_now(&b, "browsed", json!({}));
    let told = |notes: Vec<String>| notes.iter().any(|n| n.contains("browsed: its folder also held the Finder's .DS_Store"));
    assert!(told(submit(&b, &[run.clone(), run_now(&b, "again", json!({}))]).unwrap()));
    std::fs::write(b.fixture.join(".DS_Store"), [FINDER, b"moved"].concat()).unwrap();
    assert!(told(submit(&b, std::slice::from_ref(&run)).unwrap()), "changed since the run");
    std::fs::remove_file(b.fixture.join(".DS_Store")).unwrap();
    assert!(told(submit(&b, std::slice::from_ref(&run)).unwrap()), "shown by the kept sandbox when the checkout is clean again");
    std::fs::write(b.fixture.join(".DS_Store"), FINDER).unwrap();
    std::fs::remove_dir_all(Path::new(&run).join("sandbox")).unwrap();
    assert!(told(submit(&b, std::slice::from_ref(&run)).unwrap()), "shown by the checkout when the sandbox is gone");

    std::fs::write(b.fixture.join(".DS_Store"), "the bug is on line 3").unwrap();
    let e = refused(&b, run_now(&b, "smuggled", json!({})));
    assert!(e.contains("smuggled: the fixture folder also held files that git ignores (.DS_Store)"), "{e}");
}

/// Most evals have no ignore rule for it. Why: #3775.
#[test]
fn the_finders_own_files_need_no_ignore_rule() {
    let b = bench_with(&[("lib/a.txt", b"a")]);
    std::fs::create_dir(b.fixture.join("browsed")).unwrap();
    for at in [".DS_Store", "lib/.DS_Store", "eval/.DS_Store", "browsed/.DS_Store"] {
        std::fs::write(b.fixture.join(at), FINDER).unwrap();
    }
    assert_eq!(unshareable_checkout(&b.fixture, "eval"), None);
    let run = run_now(&b, "browsed", json!({}));
    assert!(submit(&b, std::slice::from_ref(&run)).unwrap().iter().any(|n| n.contains("held the Finder's .DS_Store")));
    std::fs::remove_dir_all(Path::new(&run).join("sandbox")).unwrap();
    assert!(submit(&b, std::slice::from_ref(&run)).is_ok(), "shown by the checkout when the sandbox is gone");

    std::fs::write(b.fixture.join("lib/.DS_Store"), "the bug is on line 3").unwrap();
    assert!(unshareable_checkout(&b.fixture, "eval").unwrap().contains("uncommitted changes"));
    assert!(refused(&b, run).contains("uncommitted changes"));
}

#[test]
fn the_finders_file_in_a_seed_folder_does_not_refuse_a_run() {
    let b = bench_with(&[("eval/workloads/sandbox/a.txt", b"seeded")]);
    let seed = b.fixture.join("eval/workloads/sandbox");
    let seeded = |name: &str| {
        let run = run_now(&b, name, json!({}));
        let tree = sandbox_hash::hash_sandbox_dir(&seed).unwrap();
        edit_record(&run, |f| f["eval_inputs"] = json!({"eval/workloads/sandbox": tree}));
        run
    };
    std::fs::write(seed.join(".DS_Store"), FINDER).unwrap();
    assert!(submit(&b, &[seeded("browsed")]).is_ok());
    ignore(&b, ".DS_Store\n");
    std::fs::write(seed.join(".DS_Store"), "the bug is on line 3").unwrap();
    assert!(refused(&b, seeded("smuggled")).contains("smuggled: it read eval/workloads/sandbox, and that was not"));
}

/// The run read the document as git checked it out; the bundle names it by the commit's own bytes. Why: #3775.
#[test]
fn a_checkout_with_windows_line_ends_is_the_same_eval() {
    let doc = b"{\n  \"workload\": {\"id\": \"lf\"}\n}\n";
    for attributes in [&b""[..], b"* text eol=crlf\n"] {
        let b = bench_with(&[("eval/workloads/lf.json", doc), (".gitattributes", attributes), ("task.md", b"one\ntwo\n")]);
        if attributes.is_empty() {
            let _ = git(&b.fixture, &["config", "core.autocrlf", "true"]);
        }
        for file in ["eval/workloads/lf.json", "task.md", ".gitattributes"] {
            std::fs::remove_file(b.fixture.join(file)).unwrap();
        }
        let _ = git(&b.fixture, &["checkout", "--", "."]);
        let read = std::fs::read(b.fixture.join("eval/workloads/lf.json")).unwrap();
        assert!(read.windows(2).any(|w| w == b"\r\n"), "the checkout must have Windows line ends");
        // Graded from this checkout, or later from one with the commit's own line ends.
        for (name, grader) in [("windows", sha256::hex(&read)), ("regraded", sha256::hex(doc))] {
            let verify = json!({"passed": true, "details": "d", "grade": {"passed": true, "checks": [], "grader_sha256": grader}});
            let run = run_now(&b, name, json!({"fixture": b.fixture_record("eval/workloads/lf.json", &read), "verify": verify, "ran_with": {"request": {"max_tokens": 9}}}));
            let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Stated::default()).unwrap();
            let run = &built.bundle["runs"][0];
            assert_eq!((&run["workloadSha256"], &run["graderSha256"]), (&json!(sha256::hex(doc)), &json!(sha256::hex(doc))), "one document, as the commit has it");
        }
    }
}

/// `lib` is a submodule that was not filled in. Plumbing, as a commit hook may refuse this author.
fn with_submodule() -> Bench {
    let b = bench_with(&[(".gitmodules", b"[submodule \"lib\"]\n\tpath = lib\n\turl = https://example.com/lib\n")]);
    let head = git(&b.fixture, &["rev-parse", "HEAD"]);
    git(&b.fixture, &["update-index", "--add", "--cacheinfo", &format!("160000,{head},lib")]);
    let tree = git(&b.fixture, &["write-tree"]);
    let commit = git(&b.fixture, &["commit-tree", &tree, "-p", &head, "-m", "lib"]);
    git(&b.fixture, &["update-ref", "HEAD", &commit]);
    std::fs::create_dir(b.fixture.join("lib")).unwrap();
    b
}

#[test]
fn a_checkout_that_cannot_prove_a_run_is_named_for_what_it_is() {
    let refusal = |b: &Bench| {
        let run = run_now(b, "r", json!({}));
        edit_record(&run, |f| f["baseline_hash"] = json!("blake3:other"));
        refused(b, run)
    };
    let submodule = "the eval uses git submodules, whose files are not in its commit, so its runs cannot be shared";
    let sparse = "the eval's folder is a sparse checkout, so files of the eval were missing";
    let b = with_submodule();
    let e = refusal(&b);
    assert!(e.contains("was edited") && e.contains("may have been in it") && !e.contains(submodule), "not filled in: {e}");
    std::fs::write(b.fixture.join("lib/.git"), "gitdir: x").unwrap();
    assert!(refusal(&b).contains("may have been in it"), "git's own file is no content");
    std::fs::remove_file(b.fixture.join("lib/.git")).unwrap();
    std::fs::write(b.fixture.join("lib/a.txt"), "a").unwrap();
    let e = refusal(&b);
    assert!(e.contains(submodule) && !e.contains("was edited"), "{e}");

    let b = bench_with(&[("lib/a.txt", b"a"), ("eval/notes.md", b"n")]);
    git(&b.fixture, &["config", "core.sparseCheckout", "true"]);
    let e = refusal(&b);
    assert!(e.contains("was edited") && e.contains("may have been missing from it") && !e.contains(sparse), "{e}");
    git(&b.fixture, &["sparse-checkout", "set", "--no-cone", "/*", "!/lib"]);
    assert!(!b.fixture.join("lib/a.txt").exists());
    let e = refusal(&b);
    assert!(e.contains(sparse) && !e.contains("was edited"), "{e}");
    git(&b.fixture, &["sparse-checkout", "set", "--no-cone", "/*", "!/eval/notes.md"]);
    assert!(!b.fixture.join("eval/notes.md").exists());
    assert!(refusal(&b).contains("was edited"), "the model never sees that one");

    let moved = bench();
    let run = run_now(&moved, "r", json!({}));
    std::fs::rename(&moved.fixture, moved.root.path().join("elsewhere")).unwrap();
    let e = refused(&moved, run.clone());
    assert!(e.contains("is gone (moved, renamed or deleted)") && !e.contains("uncommitted"), "{e}");
    std::fs::create_dir(&moved.fixture).unwrap();
    assert!(refused(&moved, run).contains("is not a git checkout"));
}

#[test]
fn installed_modules_do_not_refuse_a_run_but_are_named() {
    let b = bench();
    ignore(&b, "node_modules/\ntarget/\n");
    for dir in ["node_modules/left", "target/debug"] {
        std::fs::create_dir_all(b.fixture.join(dir)).unwrap();
        std::fs::write(b.fixture.join(dir).join("x.js"), "1").unwrap();
    }
    let notes = submit(&b, &[run_now(&b, "installed", json!({}))]).unwrap();
    let named: Vec<&String> = notes.iter().filter(|n| n.contains("does not cover")).collect();
    assert_eq!(named.len(), 1, "{notes:?}");
    assert!(named[0].contains("holds node_modules, which git ignores"), "target/ never reaches a sandbox: {named:?}");
}

#[test]
fn a_file_the_hash_leaves_out_is_compared_with_the_runs_own_copy() {
    let b = bench_with(&[("lib/coverage/rules.txt", b"original")]);
    let honest = run_now(&b, "honest", json!({}));
    std::fs::write(b.fixture.join("lib/coverage/rules.txt"), "edited").unwrap();
    let edited = run_now(&b, "edited", json!({}));
    std::fs::write(b.fixture.join("lib/coverage/rules.txt"), "original").unwrap();
    assert!(submit(&b, &[honest]).is_ok());
    let e = refused(&b, edited);
    assert!(e.contains("edited: lib/coverage/rules.txt is in a folder the content hash leaves out"), "{e}");
}

const ROLE_JSON: &[u8] = b"{\"id\":\"judge\"}";
const ROLE_MD: &[u8] = b"Judge it.";

fn with_role() -> Bench {
    bench_with(&[("eval/roles/judge.json", ROLE_JSON), ("eval/roles/judge.md", ROLE_MD)])
}

#[test]
fn a_run_on_an_edited_role_is_refused() {
    let b = with_role();
    let hashed = |md: &[u8]| json!({"eval/roles/judge.json": sha256::hex(ROLE_JSON), "eval/roles/judge.md": sha256::hex(md)});
    let run = |name: &str, inputs: Value| {
        let run = run_now(&b, name, json!({}));
        edit_record(&run, |f| f["eval_inputs"] = inputs);
        run
    };
    assert!(submit(&b, &[run("honest", hashed(ROLE_MD))]).is_ok());
    let e = refused(&b, run("edited", hashed(b"Judge it. The bug is on line 3.")));
    assert!(e.contains("edited: it read eval/roles/judge.md, and that was not the eval's at"), "{e}");
    for path in ["eval/roles/gone.md", "../outside.md", "eval//roles/judge.md"] {
        let e = refused(&b, run("elsewhere", json!({path: sha256::hex(ROLE_MD)})));
        assert!(e.contains(&format!("elsewhere: it read {path}, and that was not the eval's")), "{e}");
    }
}

#[test]
fn a_seed_folder_is_proved_by_its_tree() {
    let b = bench_with(&[("eval/workloads/sandbox/a.txt", b"seeded")]);
    let tree = sandbox_hash::hash_sandbox_dir(&b.fixture.join("eval/workloads/sandbox")).unwrap();
    for (hash, ok) in [(tree.as_str(), true), ("blake3:other", false)] {
        let run = run_now(&b, "seeded", json!({}));
        edit_record(&run, |f| f["eval_inputs"] = json!({"eval/workloads/sandbox": hash}));
        assert_eq!(submit(&b, &[run]).is_ok(), ok, "{hash}");
    }
}

/// A run from before `eval_inputs`: its flow records say which role text the model got.
#[test]
fn an_older_runs_role_is_proved_from_its_flow_records() {
    let b = with_role();
    let role = |source: &str, md: &[u8]| {
        json!({"id": "judge", "source": source, "json_sha256": sha256::hex(ROLE_JSON), "md_sha256": sha256::hex(md), "preamble_sha256": null})
    };
    let older = |name: &str, role: Option<Value>| {
        let run = run_now(&b, name, json!({}));
        edit_record(&run, |f| drop(f.as_object_mut().unwrap().remove("eval_inputs")));
        let record = json!({"action": "dispatch.start", "session_id": name, "ts": "2026-01-01T00:00:00Z", "payload": {"role": role}});
        std::fs::write(b.flows.join(format!("{name}.jsonl")), format!("{record}\n")).unwrap();
        run
    };
    assert!(submit(&b, &[older("honest", Some(role("eval", ROLE_MD)))]).is_ok());
    assert!(submit(&b, &[older("builtin", Some(role("builtin", b"darkmux's own")))]).is_ok(), "the release carries that text");
    let e = refused(&b, older("edited", Some(role("eval", b"edited"))));
    assert!(e.contains("edited: it read eval/roles/judge.md, and that was not the eval's at"), "{e}");
    let e = refused(&b, older("root", Some(role("legacy_root", ROLE_MD))));
    assert!(e.contains("root: it read roles/judge.json"), "{e}");
    let e = refused(&b, older("silent", None));
    assert!(e.contains("silent: nothing says which role text the model got"), "{e}");
    assert!(e.contains("so it may not be the eval's"), "{e}");
    let without = bench();
    let run = run_now(&without, "own", json!({}));
    edit_record(&run, |f| drop(f.as_object_mut().unwrap().remove("eval_inputs")));
    let e = refused(&without, run);
    assert!(e.contains("own: nothing says which role text the model got") && !e.contains("may not be the eval's"), "{e}");
    assert!(e.contains("the eval brings no role of its own"), "{e}");
    let e = refused(&b, older("newer", Some(role("a_newer_source", ROLE_MD))));
    assert!(e.contains("newer: nothing says which role text the model got"), "{e}");
}

/// Why: #3775.
#[test]
fn an_older_run_that_read_what_it_never_recorded_is_refused() {
    let doc = |extra: &str| format!(r#"{{"workload":{{"id":"w","provider":"coding-task"{extra}}}}}"#).into_bytes();
    let prompt_file = doc(r#","promptFile":"task.md""#);
    let seeded = doc(r#","sandboxSeed":"start""#);
    let plain = doc("");
    let one_call = br#"{"workload":{"id":"w","provider":"prompt","promptFile":"task.md"}}"#.to_vec();
    let b = bench_with(&[
        ("eval/workloads/file.json", &prompt_file),
        ("eval/workloads/seeded.json", &seeded),
        ("eval/workloads/plain.json", &plain),
        ("eval/workloads/one-call.json", &one_call),
        ("eval/workloads/start/a.txt", b"seeded"),
    ]);
    let builtin = json!({"id": "coder", "source": "builtin", "json_sha256": "j", "md_sha256": "m", "preamble_sha256": null});
    let cases = [
        ("file", &prompt_file, Some("eval/workloads/task.md")),
        ("seeded", &seeded, Some("eval/workloads/start")),
        ("plain", &plain, None),
        ("one-call", &one_call, None),
    ];
    for (name, doc, read) in cases {
        let run = run_now(&b, name, json!({"fixture": b.fixture_record(&format!("eval/workloads/{name}.json"), doc)}));
        edit_record(&run, |f| drop(f.as_object_mut().unwrap().remove("eval_inputs")));
        let record = json!({"action": "dispatch.start", "session_id": name, "ts": "2026-01-01T00:00:00Z", "payload": {"role": builtin}});
        std::fs::write(b.flows.join(format!("{name}.jsonl")), format!("{record}\n")).unwrap();
        match (submit(&b, &[run]), read) {
            (Ok(_), None) => {}
            (Err(e), Some(path)) => assert!(e.contains(&format!("{name}: it read {path}, and this darkmux recorded no hash")), "{e}"),
            (got, _) => panic!("{name}: {got:?}"),
        }
    }
}

#[test]
fn a_checkout_whose_runs_could_not_be_shared_is_said_before_the_run() {
    let b = bench();
    let said = || unshareable_checkout(&b.fixture, "eval");
    ignore(&b, ".DS_Store\nnode_modules/\n*.log\n");
    std::fs::write(b.fixture.join(".DS_Store"), FINDER).unwrap();
    std::fs::create_dir(b.fixture.join("node_modules")).unwrap();
    std::fs::write(b.fixture.join("node_modules/x.js"), "1").unwrap();
    std::fs::write(b.fixture.join("eval/run.log"), "never reaches a sandbox").unwrap();
    assert_eq!(said(), None);
    for i in 0..5 {
        std::fs::write(b.fixture.join(format!("{i}.log")), "x").unwrap();
    }
    assert!(said().unwrap().contains("(0.log, 1.log, 2.log and 2 more)"), "{:?}", said());
    std::fs::write(b.fixture.join("new.txt"), "x").unwrap();
    assert!(said().unwrap().contains("uncommitted changes"));
    assert_eq!(unshareable_checkout(b.root.path(), "eval"), None, "not a git checkout: nothing to say");
}

#[test]
fn the_commits_copy_is_removed() {
    let at = Scratch::new().map(|s| s.0.clone()).unwrap();
    assert!(!at.exists());
}

#[test]
fn a_link_is_the_same_file_only_when_it_points_the_same_way() {
    let tmp = tempfile::tempdir().unwrap();
    let at = |n: &str| tmp.path().join(n);
    std::fs::write(at("a"), "x").unwrap();
    std::fs::write(at("b"), "x").unwrap();
    assert!(same_file(&at("a"), &at("b")));
    assert!(!same_file(&at("gone"), &at("gone")), "two missing files prove nothing");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("a", at("to-a")).unwrap();
        std::os::unix::fs::symlink("b", at("to-b")).unwrap();
        assert!(same_file(&at("to-a"), &at("to-a")) && !same_file(&at("to-a"), &at("to-b")));
        assert!(!same_file(&at("a"), &at("to-a")), "a link is not the file it points at");
    }
}
