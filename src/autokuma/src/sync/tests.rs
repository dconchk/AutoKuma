use super::*;
use crate::sources::file_source::FileSource;
use serde_json::json;
use std::{fs, path::Path};
use tempfile::tempdir;

fn file_state(data_dir: &Path, monitor_dir: &Path) -> Arc<AppState> {
    let config = serde_json::from_value(json!({
        "kuma": {"url": "http://127.0.0.1", "tls": {}},
        "docker": {"enabled": false},
        "files": {"follow_symlinks": true},
        "kubernetes": {},
        "static_monitors": monitor_dir,
        "data_path": data_dir,
        "delete_grace_period": 3600
    }))
    .unwrap();
    Arc::new(AppState::new(Arc::new(config)).unwrap())
}

#[tokio::test]
async fn partial_inventory_cannot_schedule_or_consume_deletions() {
    let root = tempdir().unwrap();
    let mut sources: Vec<Box<dyn Source>> = Vec::new();
    for (id, name) in [(1, "first"), (2, "second")] {
        let dir = root.path().join(name);
        fs::create_dir(&dir).unwrap();
        let monitor = json!({"type":"http", "id":id, "name":name, "url":"http://localhost/"});
        fs::write(dir.join(format!("{name}.json")), monitor.to_string()).unwrap();
        let state = file_state(&root.path().join(format!("db-{name}")), &dir);
        sources.push(Box::new(FileSource::new(state)));
    }
    let db_state = file_state(&root.path().join("sync-db"), root.path());
    let current = SourceInventory::collect(&mut sources, &HashMap::new())
        .await
        .unwrap()
        .desired;
    assert_eq!(current.len(), 2);
    let missing = EntitySelector::Monitor("second".to_owned(), 2);

    // A failed scan must neither enqueue a new retirement nor consume an overdue one.
    let directory = root.path().join("second");
    fs::remove_dir_all(&directory).unwrap();
    for attempt in 0..2 {
        if attempt == 1 {
            db_state
                .db
                .request_to_delete(
                    missing.clone(),
                    chrono::Utc::now() - chrono::Duration::hours(1),
                )
                .unwrap();
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join("second.json"), [0xff]).unwrap();
        }
        let due = SourceInventory::collect(&mut sources, &current)
            .await
            .and_then(|inventory| inventory.take_due_deletions(&db_state));
        assert!(due.is_err());
        assert_eq!(db_state.db.pending_deletion_count(), attempt);
    }

    fs::remove_file(directory.join("second.json")).unwrap();
    let inventory = SourceInventory::collect(&mut sources, &current)
        .await
        .unwrap();
    assert_eq!(inventory.missing.len(), 1);
    assert_eq!(
        inventory.take_due_deletions(&db_state).unwrap(),
        vec![missing]
    );
    assert_eq!(db_state.db.pending_deletion_count(), 0);
    // A subsequent complete empty source can also schedule a new retirement normally.
    assert!(inventory.take_due_deletions(&db_state).unwrap().is_empty());
    assert_eq!(db_state.db.pending_deletion_count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn directory_walk_errors_are_collection_errors() {
    let root = tempdir().unwrap();
    let dir = root.path().join("monitors");
    fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
    let mut source = FileSource::new(file_state(&root.path().join("db"), &dir));
    assert!(source.get_entities().await.is_err());
}

#[tokio::test]
async fn malformed_file_entries_abort_but_new_monitor_dependencies_can_resolve_next_cycle() {
    let root = tempdir().unwrap();
    let dir = root.path().join("monitors");
    fs::create_dir(&dir).unwrap();
    let mut source = FileSource::new(file_state(&root.path().join("db"), &dir));
    let path = dir.join("group.json");
    let parent = json!({"type": "group", "name": "Group"});
    let child = json!({"type": "http", "name": "Child", "url": "http://localhost", "parent_name": "group[0]"});
    fs::write(&path, json!([parent, child]).to_string()).unwrap();
    let entities = source.get_entities().await.unwrap();
    assert_eq!(entities.len(), 1);
    assert_eq!(entities[0].0, "group[0]");

    fs::write(&path, json!([parent, {"name": "missing type"}]).to_string()).unwrap();
    assert!(source.get_entities().await.is_err());
}
