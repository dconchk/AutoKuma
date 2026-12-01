use crate::{
    app_state::AppState,
    entity::{get_entity_from_value, Entity},
    error::{Error, Result},
    sources::source::Source,
    util::fill_templates,
};
use async_trait::async_trait;
use itertools::Itertools;
use kuma_client::util::ResultLogger;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use walkdir::WalkDir;

async fn get_entities_from_file<P1: AsRef<Path>, P2: AsRef<Path>>(
    state: Arc<AppState>,
    base_path: P1,
    file: P2,
) -> Result<Vec<(String, Entity)>> {
    let base_path = base_path.as_ref();
    let file = file.as_ref();
    let file_path = base_path.join(file);

    let value: serde_json::Value = if file.extension().is_some_and(|ext| ext == "json") {
        let content: String = tokio::fs::read_to_string(file_path)
            .await
            .map_err(|e| Error::IO(e.to_string()))?;

        let content = if state.config.files.preprocess {
            fill_templates(state.config.clone(), content, &tera::Context::new())?
        } else {
            content
        };

        serde_json::from_str(&content).map_err(|e| Error::DeserializeError(e.to_string()))?
    } else if file.extension().is_some_and(|ext| ext == "toml") {
        let content = tokio::fs::read_to_string(file_path)
            .await
            .map_err(|e| Error::IO(e.to_string()))?;

        let content = if state.config.files.preprocess {
            fill_templates(state.config.clone(), content, &tera::Context::new())?
        } else {
            content
        };

        toml::from_str(&content).map_err(|e| Error::DeserializeError(e.to_string()))?
    } else {
        return Ok(vec![]);
    };

    let file_id: String = file
        .ancestors()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .filter_map(|p| match p == file {
            true => p.file_stem().map(|s| s.to_string_lossy()),
            false => p.file_name().map(|s| s.to_string_lossy()),
        })
        .join("/");

    let values = match value {
        serde_json::Value::Array(entities) => entities
            .into_iter()
            .enumerate()
            .map(|(i, value)| {
                (
                    format!("{}[{}]", file_id, i),
                    value,
                    tera::Context::from_value(json!({
                        "file_index": i,
                    }))
                    .unwrap(),
                )
            })
            .collect(),
        _ => vec![(file_id, value, tera::Context::new())],
    };

    let mut entities = Vec::new();
    for (id, value, context) in values {
        match get_entity_from_value(state.clone(), id.clone(), value, context) {
            Ok(entity) => entities.push((id, entity)),
            Err(Error::NameNotFound(name)) => {
                log::warn!(
                    "[{}] Deferring {} until {} {} exists",
                    file.display(),
                    id,
                    name.type_name(),
                    name.name()
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(entities)
}

pub struct FileSource {
    state: Arc<AppState>,
}

#[async_trait]
impl Source for FileSource {
    fn name(&self) -> &'static str {
        "File"
    }

    async fn init(&mut self) -> Result<()> {
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }

    async fn get_entities(&mut self) -> Result<Vec<(String, Entity)>> {
        let configured = self.state.config.static_monitors.as_ref();
        let path = configured.map(PathBuf::from).or_else(|| {
            dirs::config_local_dir().map(|dir| dir.join("autokuma").join("static-monitors"))
        });
        match path {
            Some(path) => self.collect_directory(&path, configured.is_none()).await,
            None => Ok(vec![]),
        }
    }
}

impl FileSource {
    async fn collect_directory(
        &self,
        path: &Path,
        optional: bool,
    ) -> Result<Vec<(String, Entity)>> {
        match tokio::fs::metadata(path).await {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) if optional => return Ok(vec![]),
            Ok(_) => return Err(Error::IO(format!("{} is not a directory", path.display()))),
            Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(Error::IO(format!("{}: {}", path.display(), e))),
        }

        let files = WalkDir::new(path)
            .follow_links(self.state.config.files.follow_symlinks)
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || entry
                        .file_name()
                        .to_str()
                        .is_some_and(|s| !s.starts_with('.'))
            });
        let mut entities = Vec::new();
        for entry in files {
            let entry = entry.map_err(|e| Error::IO(e.to_string()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let relative = entry.path().strip_prefix(path).unwrap();
            let file_entities = get_entities_from_file(self.state.clone(), path, relative)
                .await
                .log_warn(std::module_path!(), |e| {
                    format!("[{}] {}", entry.path().display(), e)
                })?;
            entities.extend(file_entities);
        }
        Ok(entities)
    }

    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_an_unconfigured_monitor_directory_may_be_absent() {
        let root = tempfile::tempdir().unwrap();
        let config = serde_json::from_value(json!({
            "kuma": {"url": "http://127.0.0.1", "tls": {}},
            "docker": {}, "kubernetes": {}, "files": {}, "data_path": root.path()
        }))
        .unwrap();
        let source = FileSource::new(Arc::new(AppState::new(Arc::new(config)).unwrap()));
        let path = root.path().join("static-monitors");
        assert!(source
            .collect_directory(&path, true)
            .await
            .unwrap()
            .is_empty());
        assert!(source.collect_directory(&path, false).await.is_err());
        std::fs::write(&path, "").unwrap();
        assert!(source.collect_directory(&path, false).await.is_err());
    }
}
