use super::*;
use drive::request::Request;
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
