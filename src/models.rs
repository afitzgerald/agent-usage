use std::fs;
use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::snapshot::{AgentModels, AvailableModel, MODELS_SCHEMA, ModelCatalog, Timestamp};
use crate::storage::read_json;

pub fn is_due(previous: Option<&ModelCatalog>, now: DateTime<Utc>) -> bool {
    previous.is_none_or(|catalog| {
        catalog.schema != MODELS_SCHEMA || now - catalog.generated_at.0 >= TimeDelta::seconds(3_540)
    })
}

pub fn catalog(claude_home: &Path, codex_home: &Path, now: DateTime<Utc>) -> ModelCatalog {
    let agents = [
        ("claude", claude(claude_home)),
        ("codex", codex(codex_home)),
    ]
    .into_iter()
    .filter_map(|(agent, models)| {
        Some(AgentModels {
            agent: agent.into(),
            models: models?,
        })
    })
    .collect();
    ModelCatalog {
        schema: MODELS_SCHEMA,
        generated_at: Timestamp(now),
        agents,
    }
}

fn claude(home: &Path) -> Option<Vec<AvailableModel>> {
    let newest = fs::read_dir(home.join("cache/model-catalog"))
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().as_encoded_bytes().ends_with(b"-cc.json"))
        .filter_map(|entry| read_json::<Value>(&entry.path()).filter(Value::is_object))
        .max_by(|a, b| {
            let fetched_at = |value: &Value| value["fetchedAt"].as_f64().unwrap_or_default();
            fetched_at(a).total_cmp(&fetched_at(b))
        })?;
    Some(
        newest["catalog"]["config"]["models"]
            .as_array()?
            .iter()
            .filter(|model| model["hidden"].as_bool() != Some(true))
            .filter_map(|model| {
                let id = model["id"].as_str()?;
                Some(AvailableModel {
                    id: id.into(),
                    name: model["name"].as_str().unwrap_or(id).into(),
                    thinking_levels: levels(&model["thinking"]["effort_options"], "id"),
                })
            })
            .collect(),
    )
}

fn codex(home: &Path) -> Option<Vec<AvailableModel>> {
    let data: Value = read_json(&home.join("models_cache.json"))?;
    Some(
        data["models"]
            .as_array()?
            .iter()
            .filter(|model| model["visibility"].as_str() != Some("hide"))
            .filter_map(|model| {
                let id = model["slug"].as_str()?;
                Some(AvailableModel {
                    id: id.into(),
                    name: model["display_name"].as_str().unwrap_or(id).into(),
                    thinking_levels: levels(&model["supported_reasoning_levels"], "effort"),
                })
            })
            .collect(),
    )
}

fn levels(value: &Value, key: &str) -> Option<Vec<String>> {
    let levels: Vec<_> = value
        .as_array()?
        .iter()
        .filter_map(|entry| entry[key].as_str().map(str::to_owned))
        .collect();
    (!levels.is_empty()).then_some(levels)
}
