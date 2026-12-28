use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::quota::antigravity::{RunError, run_agy};
use crate::snapshot::{AgentModels, AvailableModel, MODELS_SCHEMA, ModelCatalog, Timestamp};
use crate::storage::read_json;

const EFFORT_ORDER: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
const MODELS_TIMEOUT: Duration = Duration::from_secs(20);

pub fn is_due(previous: Option<&ModelCatalog>, now: DateTime<Utc>) -> bool {
    previous.is_none_or(|catalog| {
        catalog.schema != MODELS_SCHEMA || now - catalog.generated_at.0 >= TimeDelta::seconds(3_540)
    })
}

pub fn catalog(
    claude_home: &Path,
    codex_home: &Path,
    antigravity_models: Option<Vec<AvailableModel>>,
    now: DateTime<Utc>,
) -> ModelCatalog {
    let agents = [
        ("claude", claude(claude_home)),
        ("codex", codex(codex_home)),
        ("antigravity", antigravity_models),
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

pub fn antigravity(bin: &Path) -> Option<Vec<AvailableModel>> {
    let output = match run_agy(bin, &["models"], MODELS_TIMEOUT) {
        Ok(output) => output,
        Err(RunError::NotFound) => return None,
        Err(RunError::TimedOut) => {
            eprintln!("agent-usage: Antigravity models command timed out");
            return None;
        }
        Err(RunError::Spawn(error)) => {
            eprintln!("agent-usage: Antigravity couldn't run agy models: {error}");
            return None;
        }
    };
    if !output.status.success() {
        eprintln!(
            "agent-usage: Antigravity models command failed (exit {:?})",
            output.status.code()
        );
        return None;
    }
    let models = parse_antigravity(&String::from_utf8_lossy(&output.stdout));
    (!models.is_empty()).then_some(models)
}

fn parse_antigravity(text: &str) -> Vec<AvailableModel> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, (String, Vec<&'static str>)> = HashMap::new();

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (raw_id, raw_name) = match line.split_once('\t') {
            Some((id, name)) => (id.trim(), name.trim()),
            None => match line.split_once(char::is_whitespace) {
                Some((id, name)) => (id.trim(), name.trim()),
                None => (line, line),
            },
        };
        if raw_id.is_empty() {
            continue;
        }
        let raw_name = if raw_name.is_empty() {
            raw_id
        } else {
            raw_name
        };

        let (base_id, base_name, effort) = split_effort(raw_id, raw_name);
        let entry = grouped.entry(base_id.to_owned()).or_insert_with(|| {
            order.push(base_id.to_owned());
            (base_name.to_owned(), Vec::new())
        });
        if let Some(level) = effort
            && !entry.1.contains(&level)
        {
            entry.1.push(level);
        }
    }

    order
        .into_iter()
        .filter_map(|id| {
            let (name, mut levels) = grouped.remove(&id)?;
            levels.sort_by_key(|level| {
                EFFORT_ORDER
                    .iter()
                    .position(|known| known == level)
                    .unwrap_or(EFFORT_ORDER.len())
            });
            let thinking_levels =
                (!levels.is_empty()).then(|| levels.into_iter().map(str::to_owned).collect());
            Some(AvailableModel {
                id,
                name,
                thinking_levels,
            })
        })
        .collect()
}

fn split_effort<'a>(id: &'a str, name: &'a str) -> (&'a str, &'a str, Option<&'static str>) {
    for &level in &EFFORT_ORDER {
        let Some(base_id) = id.strip_suffix(level).and_then(|s| s.strip_suffix('-')) else {
            continue;
        };
        if base_id.is_empty() {
            continue;
        }
        // Require the display name to end with a matching parenthesized effort
        // label, e.g. "Gemini Neon (XHigh)", so models whose IDs happen to end
        // with another word stay untouched.
        if let Some(inner) = name.strip_suffix(')').and_then(|s| {
            let open = s.rfind(" (")?;
            Some((&s[..open], &s[open + 2..]))
        }) && inner.1.eq_ignore_ascii_case(level)
        {
            return (base_id, inner.0, Some(level));
        }
    }
    (id, name, None)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_antigravity_effort_variants_in_picker_order() {
        let output = "\
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-xhigh\tGemini Neon (XHigh)
gemini-4-neon-medium\tGemini Neon (Medium)
gemini-4-neon-low\tGemini Neon (Low)
gemini-4-carbon-medium\tGemini Carbon (Medium)
gemini-4-carbon-high\tGemini Carbon (High)
gemini-4-carbon-low\tGemini Carbon (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
gemini-pro-orchestrator\tOrchestrator (Carbon)
";
        let models = parse_antigravity(output);
        assert_eq!(
            models,
            vec![
                AvailableModel {
                    id: "gemini-4-neon".into(),
                    name: "Gemini Neon".into(),
                    thinking_levels: Some(vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "xhigh".into(),
                    ]),
                },
                AvailableModel {
                    id: "gemini-4-carbon".into(),
                    name: "Gemini Carbon".into(),
                    thinking_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
                },
                AvailableModel {
                    id: "gemini-pro-orchestrator-neon".into(),
                    name: "Orchestrator (Neon)".into(),
                    thinking_levels: None,
                },
                AvailableModel {
                    id: "gemini-pro-orchestrator".into(),
                    name: "Orchestrator (Carbon)".into(),
                    thinking_levels: None,
                },
            ]
        );
    }
}
