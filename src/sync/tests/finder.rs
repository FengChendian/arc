use super::*;
use drive::request::{EXCLUDED, Request};
use serde_json::{Value, json};
use std::{io::Write, time::Duration};

#[path = "protocol.rs"]
mod protocol;
#[path = "support.rs"]
mod support;
use support::*;

fn mount(s: &Storage) -> (tempfile::TempDir, Binding) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join(Uuid::new_v4().to_string());
    fs::create_dir(&root).unwrap();
    let mut b = Binding::prepare(s, "docs", &root, &[]).unwrap();
    b.sync(s);
    assert_eq!(b.error, None);
    (temp, b)
}

fn call(b: &mut Binding, s: &Storage, value: Value) -> Result<Value> {
    let r: Request = serde_json::from_value(value).unwrap();
    let _lock = b.load_snapshot()?;
    b.provider_request(s, &r)
}

#[test]
fn finder_rejects_excluded_moves_and_new_peer_aliases_before_staging() {
    let (s, bucket) = protocol::seeded(&[(".ignore", "*.tmp\n"), ("draft", "only copy")]);
    let (_first, mut a) = mount(&s);
    let (second, mut b) = mount(&s);
    let list = call(&mut a, &s, json!({"op":"list","id":"root"})).unwrap();
    let src = &list["items"][1];
    let rename = json!({"op":"modify","id":src["id"],"version":src["version"],
        "parent":"root","name":"draft.tmp"});
    assert_eq!(call(&mut a, &s, rename), Err(EXCLUDED));
    assert_eq!(bucket.lock().unwrap().objects["docs/draft"], b"only copy");
    assert!(!a.staged("draft.tmp").exists());
    call(
        &mut a,
        &s,
        json!({"op":"create","parent":"root","name":"É","folder":true}),
    )
    .unwrap();
    let input = second.path().join("edit");
    fs::write(&input, "local").unwrap();
    let before = bucket.lock().unwrap().objects.clone();
    for name in ["É", "é", "e\u{301}"] {
        let create = json!({"op":"create","name":name,"parent":"root","path":input});
        assert!(call(&mut b, &s, create).is_err());
        assert!(!b.staged(name).exists());
    }
    assert_eq!(bucket.lock().unwrap().objects, before);
}

#[test]
fn finder_reuses_a_name_after_committed_file_and_directory_deletes() {
    let (s, bucket) = protocol::seeded(&[("item", "first"), ("keep", "unchanged")]);
    let (tmp, mut a) = mount(&s);
    let (_other, mut b) = mount(&s);
    let item = |b: &mut Binding| {
        call(b, &s, json!({"op":"list","id":"root"})).unwrap()["items"][0].clone()
    };
    let delete = |b: &mut Binding, old: &Value| {
        call(
            b,
            &s,
            json!({"op":"delete","id":old["id"],"version":old["version"]}),
        )
        .unwrap();
    };
    let file = item(&mut a);
    delete(&mut a, &file);
    let folder = call(
        &mut a,
        &s,
        json!({"op":"create","parent":"root","name":"item","folder":true}),
    )
    .unwrap();
    assert_ne!(file["id"], folder["item"]["id"]);
    assert_eq!(item(&mut b)["folder"], true);
    delete(&mut a, &folder["item"]);
    let input = tmp.path().join("new");
    fs::write(&input, "replacement").unwrap();
    call(
        &mut a,
        &s,
        json!({"op":"create","parent":"root","name":"item","path":input}),
    )
    .unwrap();
    let replacement = item(&mut b);
    assert_eq!(replacement["folder"], false);
    let output = tmp.path().join("fetched");
    call(
        &mut b,
        &s,
        json!({"op":"fetch","id":replacement["id"],"path":output}),
    )
    .unwrap();
    assert_eq!(fs::read(output).unwrap(), b"replacement");
    assert_eq!(bucket.lock().unwrap().objects["docs/keep"], b"unchanged");
}

#[test]
fn finder_rejects_partial_directory_moves_and_deletes_before_writing() {
    let (s, bucket) = protocol::seeded(&[
        ("tree/.ignore", "*.log\n"),
        ("tree/sub/secret.log", "hidden"),
        ("tree/view", "visible"),
        ("keep", "other"),
    ]);
    let (_tmp, mut b) = mount(&s);
    let list = |b: &mut Binding| call(b, &s, json!({"op":"list","id":"working"})).unwrap();
    let before = list(&mut b);
    let folder = &before["items"][1];
    assert_eq!(folder["name"], "tree");
    assert!(!before.to_string().contains("secret.log"));
    let original = bucket.lock().unwrap().objects.clone();
    for op in ["modify", "delete"] {
        let request = json!({"op":op,"id":folder["id"],"version":folder["version"],
            "parent":"root","name":"moved","folder":true,"recursive":true});
        assert_eq!(call(&mut b, &s, request), Err(EXCLUDED));
        assert_eq!(bucket.lock().unwrap().objects, original);
        assert!(b.tracks.values().all(|t| t.pending.is_empty()));
        assert_eq!(list(&mut b), before);
    }
}

#[test]
fn finder_moves_and_deletes_complete_directories_with_rules() {
    let (s, bucket) = protocol::seeded(&[
        ("tree/.ignore", "*.log\n"),
        ("tree/view", "visible"),
        ("keep", "other"),
    ]);
    let (_tmp, mut b) = mount(&s);
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    let folder = &list["items"][1];
    let moved = call(
        &mut b,
        &s,
        json!({"op":"modify","id":folder["id"],
        "version":folder["version"],"parent":"root","name":"moved","folder":true}),
    )
    .unwrap();
    let item = &moved["item"];
    assert_eq!(item["id"], folder["id"]);
    {
        let state = bucket.lock().unwrap();
        assert_eq!(state.objects["docs/moved/.ignore"], b"*.log\n");
        assert_eq!(state.objects["docs/moved/view"], b"visible");
        assert!(!state.objects.keys().any(|k| k.starts_with("docs/tree/")));
    }
    call(
        &mut b,
        &s,
        json!({"op":"delete","id":item["id"],
        "version":item["version"],"recursive":true}),
    )
    .unwrap();
    let state = bucket.lock().unwrap();
    assert!(!state.objects.keys().any(|k| k.starts_with("docs/moved/")));
    assert_eq!(state.objects["docs/keep"], b"other");
}

#[test]
fn finder_rule_rename_checks_source_before_staging_and_can_detach() {
    let (s, bucket) = protocol::seeded(&[("rules.txt", "*.txt\n"), ("keep", "other")]);
    let (tmp, mut b) = mount(&s);
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    let src = &list["items"][1];
    let mut rename = json!({"op":"modify","id":src["id"],"version":src["version"],
        "parent":"root","name":".IgNoRe"});
    let original = bucket.lock().unwrap().objects.clone();
    assert_eq!(call(&mut b, &s, rename.clone()), Err(EXCLUDED));
    assert_eq!(bucket.lock().unwrap().objects, original);
    assert!(!b.staged(".IgNoRe").exists());
    b.remove_domain().unwrap();

    // A rename that leaves the source visible must still work, including
    // when Finder supplies new content in the same operation.
    let changed = tmp.path().join("changed");
    fs::write(&changed, "*.tmp\n").unwrap();
    rename["path"] = json!(changed);
    let moved = call(&mut b, &s, rename).unwrap();
    assert_eq!(moved["item"]["id"], src["id"]);
    assert!(
        !bucket
            .lock()
            .unwrap()
            .objects
            .contains_key("docs/rules.txt")
    );
    b.remove_domain().unwrap();
}

#[test]
fn finder_can_detach_after_legacy_rule_rename_without_losing_edits() {
    let (s, bucket) = protocol::seeded(&[("rules.txt", "*.txt\n"), ("keep", "other")]);
    let (tmp, mut b) = mount(&s);
    let path = tmp.path().join("rules");
    fs::write(&path, "*.txt\n").unwrap();
    call(
        &mut b,
        &s,
        json!({"op":"create","name":".ignore","parent":"root","path":path}),
    )
    .unwrap();
    // Simulate the source deletion left behind by an earlier release.
    let dir = b.history_dir().unwrap();
    let t = b.tracks.get_mut("rules.txt").unwrap();
    assert!(t.excluded);
    t.observe(history::Content::Deleted, b.drive_id);
    t.save(&dir).unwrap();
    let original = bucket.lock().unwrap().objects.clone();
    let staged = b.staged("rules.txt");
    fs::write(&staged, "new edit").unwrap();
    assert!(b.remove_domain().is_err());
    assert_eq!(fs::read(&staged).unwrap(), b"new edit");
    fs::remove_file(&staged).unwrap();
    b.remove_domain().unwrap();
    assert_eq!(bucket.lock().unwrap().objects, original);
}

#[test]
fn finder_reloads_shared_rules_before_publishing_changes() {
    let (s, bucket) = protocol::seeded(&[
        (".ignore", "*.tmp\n.ignore\n"),
        ("sub/.ignore", "!keep.tmp\n"),
        ("sub/keep.tmp", "keep"),
        ("sub/drop.TMP", "private"),
        ("readme.txt", "visible"),
    ]);
    let (tmp, mut first) = mount(&s);
    let (_peer, mut second) = mount(&s);
    let list = |b: &mut Binding| call(b, &s, json!({"op":"list","id":"working"})).unwrap();
    let names = |v: &Value| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let before = list(&mut first);
    assert_eq!(
        names(&before),
        [".ignore", "readme.txt", "sub", ".ignore", "keep.tmp"]
    );
    let report = ExclusionReport::scan(&second.local, second.drive_id, second.repo_id()).unwrap();
    assert_eq!(report.types[".tmp"], 1);
    assert_eq!(report.sources["sub/.ignore"], ["!keep.tmp"]);
    let path = tmp.path().join("rules");
    fs::write(&path, "*.txt\n").unwrap();
    let rule = &before["items"][0];
    let edit = json!({"op":"modify","id":rule["id"],"version":rule["version"],
        "parent":"root","name":".ignore","path":path});
    call(&mut first, &s, edit).unwrap();
    bucket.lock().unwrap().requests.clear();
    let after = list(&mut second);
    assert_eq!(
        names(&after),
        [".ignore", "sub", ".ignore", "drop.TMP", "keep.tmp"]
    );
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/readme.txt"], b"visible");
    assert!(
        state
            .requests
            .iter()
            .all(|r| !r.starts_with("GET /shared/docs/sub/drop.TMP ")
                && !r.starts_with("GET /shared/docs/readme.txt ")
                && !r.starts_with("DELETE "))
    );
    drop(state);
    let create = json!({"op":"create","parent":"root","name":"blocked.txt","path":path});
    assert!(call(&mut second, &s, create).is_err());
    assert!(
        !bucket
            .lock()
            .unwrap()
            .objects
            .contains_key("docs/blocked.txt")
    );
}

#[test]
fn finder_keeps_staged_edits_private_until_peer_removes_rule() {
    let (s, bucket) = protocol::seeded(&[("a.log", "original"), ("keep", "other")]);
    let (left, mut first) = mount(&s);
    let (right, mut second) = mount(&s);
    let opened = call(&mut first, &s, json!({"op":"list","id":"root"})).unwrap();
    let file = &opened["items"][0];
    let path = right.path().join("rules");
    fs::write(&path, "*.log\n").unwrap();
    let create = json!({"op":"create","parent":"root","name":".ignore","path":path});
    let added = call(&mut second, &s, create).unwrap();
    let rule = &added["item"];

    // The first device still has an editor open against the old catalog.
    let edit = left.path().join("edit");
    fs::write(&edit, "private").unwrap();
    let save = json!({"op":"modify","id":file["id"],"version":file["version"],
        "parent":"root","name":"a.log","path":edit});
    assert!(call(&mut first, &s, save).is_err());
    assert_eq!(bucket.lock().unwrap().objects["docs/a.log"], b"original");
    assert_eq!(fs::read(first.staged("a.log")).unwrap(), b"private");
    assert!(first.tracks["a.log"].excluded);

    let delete = json!({"op":"delete","id":rule["id"],"version":rule["version"]});
    call(&mut second, &s, delete).unwrap();
    first.sync(&s);
    assert_eq!(first.error, None);
    assert!(!first.tracks["a.log"].excluded);
    assert_eq!(bucket.lock().unwrap().objects["docs/a.log"], b"private");
    assert!(!first.staged("a.log").exists());
}

#[test]
fn finder_restores_missing_rule_cache_and_rejects_invalid_edits() {
    let (s, bucket) = protocol::seeded(&[(".ignore", "*.log"), ("secret.log", "private")]);
    let (tmp, mut b) = mount(&s);
    let dir = b.history_dir().unwrap();
    let t = b.tracks.get_mut(".ignore").unwrap();
    t.rule_text = None;
    t.save(&dir).unwrap();
    b.sync(&s);
    assert_eq!(b.error, None);
    assert_eq!(b.tracks[".ignore"].rule_text.as_deref(), Some("*.log"));
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let rule = &list["items"][0];
    let path = tmp.path().join("bad");
    fs::write(&path, "[").unwrap();
    let edit = json!({"op":"modify","id":rule["id"],"version":rule["version"],
        "parent":"root","name":".ignore","path":path});
    assert!(call(&mut b, &s, edit).is_err());
    assert_eq!(bucket.lock().unwrap().objects["docs/.ignore"], b"*.log");
    assert!(!b.staged(".ignore").exists());
}

#[test]
fn finder_eviction_and_changes_never_read_or_delete_bodies() {
    let (s, bucket) = protocol::seeded(&[("dir/a", "abc")]);
    let (tmp, mut b) = mount(&s);
    bucket.lock().unwrap().requests.clear();
    let list = call(&mut b, &s, json!({"op":"list","id":"working"})).unwrap();
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let file = items.iter().find(|i| i["name"] == "a").unwrap();
    let folder = items.iter().find(|i| i["name"] == "dir").unwrap();
    assert_eq!(file["parent"], folder["id"]);
    assert!(!b.local.join("dir").exists());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(
        bucket
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|r| !r.starts_with("GET /shared/docs/dir/a ") && !r.starts_with("DELETE "))
    );
    let dest = tmp.path().join("fetched");
    let mut fetch = json!({"op":"fetch","id":file["id"],"version":file["version"],"path":dest});
    call(&mut b, &s, fetch.clone()).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"abc");
    fs::remove_file(&dest).unwrap();
    fetch["version"] = json!("old");
    assert!(call(&mut b, &s, fetch).is_err());
    assert!(!dest.exists());
    let delta = call(
        &mut b,
        &s,
        json!({"op":"changes","id":"working","anchor":list["anchor"]}),
    )
    .unwrap();
    assert_eq!(delta["deleted"], json!([]));
    assert_eq!(delta["items"], json!([]));
    assert!(
        call(
            &mut b,
            &s,
            json!({"op":"changes","id":"working","anchor":"invalid"})
        )
        .is_err()
    );
}

#[test]
fn finder_edits_moves_stale_versions_and_explicit_delete() {
    let (s, bucket) = protocol::seeded(&[("keep", "other")]);
    let (tmp, mut b) = mount(&s);
    let path = tmp.path().join("new");
    fs::write(&path, "hello").unwrap();
    let create = json!({"op":"create","parent":"root","name":"new","path":path});
    let a = call(&mut b, &s, create.clone()).unwrap()["item"].clone();
    assert!(call(&mut b, &s, create).is_err());
    assert!(!b.staged("new").exists());
    fs::write(&path, "edit").unwrap();
    let edit = json!({"op":"modify","id":a["id"],"version":a["version"],"parent":"root","name":"new","path":path});
    let edited = call(&mut b, &s, edit.clone()).unwrap()["item"].clone();
    assert_eq!(edited["id"], a["id"]);
    assert_ne!(edited["version"], a["version"]);
    assert!(call(&mut b, &s, edit).is_err());
    let moved = call(&mut b, &s, json!({"op":"modify","id":a["id"],"version":edited["version"],"parent":"root","name":"moved"})).unwrap()["item"].clone();
    assert_eq!(moved["id"], a["id"]);
    assert_eq!(bucket.lock().unwrap().objects["docs/moved"], b"edit");
    assert!(!bucket.lock().unwrap().objects.contains_key("docs/new"));
    let anchor = call(&mut b, &s, json!({"op":"anchor"})).unwrap();
    call(
        &mut b,
        &s,
        json!({"op":"delete","id":a["id"],"version":moved["version"]}),
    )
    .unwrap();
    let delta = call(
        &mut b,
        &s,
        json!({"op":"changes","id":"working","anchor":anchor["anchor"]}),
    )
    .unwrap();
    assert_eq!(delta["deleted"], json!([a["id"]]));
    assert!(!bucket.lock().unwrap().objects.contains_key("docs/moved"));
}

#[test]
fn finder_clearing_drive_needs_approval_and_unicode_aliases_are_rejected() {
    assert_eq!(drive::fold("É.txt"), drive::fold("e\u{301}.TXT"));
    let (s, bucket) = protocol::seeded(&[("last", "data")]);
    let (_tmp, mut b) = mount(&s);
    let a = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap()["items"][0].clone();
    for name in ["../escape", ".arcsync", ".DS_Store", "LAST"] {
        assert!(
            call(
                &mut b,
                &s,
                json!({"op":"create","parent":"root","name":name,"folder":true})
            )
            .is_err()
        );
    }
    let delete = json!({"op":"delete","id":a["id"],"version":a["version"]});
    assert_eq!(
        call(&mut b, &s, delete.clone()),
        Err(SyncError::ConfirmDeletes)
    );
    assert!(bucket.lock().unwrap().objects.contains_key("docs/last"));
    assert!(b.approve_deletes());
    b.sync(&s);
    assert_eq!(b.error, None);
    assert!(!bucket.lock().unwrap().objects.contains_key("docs/last"));
    call(&mut b, &s, delete).unwrap();
}

#[test]
fn finder_concurrent_edit_keeps_staged_bytes_for_conflict_resolution() {
    let (s, bucket) = protocol::seeded(&[("a", "base")]);
    let (left, mut b) = mount(&s);
    let (right, mut other) = mount(&s);
    let edit = |b: &mut Binding, temp: &tempfile::TempDir, text: &str| {
        let path = temp.path().join("edit");
        fs::write(&path, text).unwrap();
        let a = call(b, &s, json!({"op":"list","id":"root"})).unwrap()["items"][0].clone();
        json!({"op":"modify","id":a["id"],"parent":"root","name":"a","version":a["version"],"path":path})
    };
    let local = edit(&mut b, &left, "local");
    let remote = edit(&mut other, &right, "remote");
    call(&mut other, &s, remote).unwrap();
    assert_eq!(call(&mut b, &s, local), Err(CONFLICT));
    assert_eq!(fs::read(b.staged("a")).unwrap(), b"local");
    assert_eq!(bucket.lock().unwrap().objects["docs/a"], b"remote");
    let mut reopened: Binding = serde_json::from_value(serde_json::to_value(b).unwrap()).unwrap();
    drop(reopened.load_snapshot().unwrap());
    assert_eq!(reopened.issues().len(), 1);
    assert!(reopened.choose(reopened.resolution("a", Choice::Local).unwrap()));
    reopened.sync(&s);
    assert_eq!(reopened.error, None);
    assert_eq!(bucket.lock().unwrap().objects["docs/a"], b"local");
    assert!(!reopened.staged("a").exists());
}

#[test]
fn finder_stale_recursive_delete_cannot_remove_new_children() {
    let (s, bucket) = protocol::seeded(&[("tree/a", "base"), ("keep", "other")]);
    let (_left, mut b) = mount(&s);
    let (right, mut other) = mount(&s);
    let dir = |b: &mut Binding| {
        let children = call(b, &s, json!({"op":"list","id":"root"})).unwrap();
        children["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["folder"] == true)
            .unwrap()
            .clone()
    };
    let before = dir(&mut b);
    let path = right.path().join("new");
    fs::write(&path, b"new").unwrap();
    let parent = dir(&mut other);
    call(
        &mut other,
        &s,
        json!({"op":"create","name":"b","parent":parent["id"],"path":path}),
    )
    .unwrap();
    let delete =
        json!({"op":"delete","id":before["id"],"version":before["version"],"recursive":true});
    assert!(call(&mut b, &s, delete).is_err());
    assert_eq!(bucket.lock().unwrap().objects["docs/tree/b"], b"new");
    assert_eq!(bucket.lock().unwrap().objects["docs/tree/a"], b"base");
}

#[test]
fn finder_failed_read_does_not_publish_partial_data() {
    let (s, bucket) = protocol::seeded(&[("a", "first")]);
    let (temp, mut b) = mount(&s);
    let item = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap()["items"][0].clone();
    let path = temp.path().join("out");
    bucket.lock().unwrap().fail = Some("GET /shared/docs/a ".into());
    let fetch = json!({"op":"fetch","id":item["id"],"version":item["version"],"path":path});
    assert!(call(&mut b, &s, fetch.clone()).is_err());
    assert!(!path.exists());
    bucket.lock().unwrap().fail = None;
    call(&mut b, &s, fetch).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"first");
}

#[test]
fn finder_case_rename_retains_identity_and_uses_server_copy() {
    let (s, bucket) = protocol::seeded(&[("draft.txt", "original")]);
    let (_tmp, mut b) = mount(&s);
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    let old = &list["items"][0];
    bucket.lock().unwrap().requests.clear();
    let result=call(&mut b,&s,json!({"op":"modify","id":old["id"],"version":old["version"],"parent":"root","name":"Draft.TXT"})).unwrap();
    assert_eq!(result["item"]["id"], old["id"]);
    assert_eq!(result["item"]["name"], "Draft.TXT");
    assert!(
        b.tracks["Draft.TXT"]
            .seen
            .contains(old["version"].as_str().unwrap())
    );
    let state = bucket.lock().unwrap();
    assert!(!state.objects.contains_key("docs/draft.txt"));
    assert_eq!(state.objects["docs/Draft.TXT"], b"original");
    assert!(
        state
            .requests
            .iter()
            .any(|r| r.contains("x-amz-copy-source-if-match"))
    );
    assert!(
        !state
            .requests
            .iter()
            .any(|r| r.starts_with("GET /shared/docs/draft.txt "))
    );
}

#[test]
fn finder_folder_case_rename_preserves_ids_without_body_transfers() {
    let (s, bucket) = protocol::seeded(&[
        ("Tree/.ignore", "*.tmp\n"),
        ("Tree/dir/file", "unchanged"),
        ("Tree/empty/", ""),
    ]);
    let (_tmp, mut b) = mount(&s);
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    let old = &list["items"][0];
    bucket.lock().unwrap().requests.clear();
    let result=call(&mut b,&s,json!({"op":"modify","id":old["id"],"version":old["version"],"parent":"root","name":"TREE","folder":true})).unwrap();
    assert_eq!(result["item"]["id"], old["id"]);
    assert_eq!(result["item"]["name"], "TREE");
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/TREE/dir/file"], b"unchanged");
    assert!(state.objects.contains_key("docs/TREE/empty/"));
    assert!(!state.objects.keys().any(|k| k.starts_with("docs/Tree/")));
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|r| r.contains("x-amz-copy-source-if-match"))
            .count(),
        2
    );
    assert!(!state.requests.iter().any(
        |r| r.starts_with("GET /shared/docs/Tree/") || r.starts_with("GET /shared/docs/TREE/")
    ));
}

#[test]
fn finder_moves_files_and_trees_to_another_parent_without_body_transfers() {
    let (s, bucket) = protocol::seeded(&[
        ("draft", "hello"),
        ("tree/sub/data", "body"),
        ("tree/.ignore", "*.log\n"),
        ("tree/empty/", ""),
        ("target/keep", "keep"),
    ]);
    let (_tmp, mut b) = mount(&s);
    let list = call(&mut b, &s, json!({"op":"list","id":"root"})).unwrap();
    let item = |name: &str| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap()
            .clone()
    };
    let parent = item("target");
    let original = b.tracks["tree/sub/data"].base.as_ref().unwrap().step.rev;
    bucket.lock().unwrap().requests.clear();
    for (src, is_dir) in [("draft", false), ("tree", true)] {
        let old = item(src);
        let request = json!({"op":"modify","id":old["id"],"version":old["version"],
            "parent":parent["id"],"name":src,"folder":is_dir});
        let moved = call(&mut b, &s, request).unwrap();
        assert_eq!(moved["item"]["id"], old["id"]);
        assert_eq!(moved["item"]["parent"], parent["id"]);
    }
    assert_eq!(
        b.tracks["target/tree/sub/data"]
            .base
            .as_ref()
            .unwrap()
            .step
            .parents,
        [original]
    );
    let state = bucket.lock().unwrap();
    assert_eq!(state.objects["docs/target/draft"], b"hello");
    assert_eq!(state.objects["docs/target/tree/sub/data"], b"body");
    assert!(state.objects.contains_key("docs/target/tree/empty/"));
    assert_eq!(
        state
            .requests
            .iter()
            .filter(|r| r.contains("x-amz-copy-source-if-match"))
            .count(),
        3
    );
    assert!(
        !state
            .requests
            .iter()
            .any(|r| r.starts_with("GET /shared/docs/") && !r.contains("/.arcsync/"))
    );
}
