//! The models this account can use, asked of the service that runs them, so a new model shows up
//! without an update of the app. Neither way spends tokens.
//! - `Backend::ClaudeCode`: the CLI's answer to `initialize` lists them (see `cli::models`).
//! - `Backend::Anthropic`: the Models API (`GET /v1/models`).

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use super::{cli, AgentConfig, Backend, DEFAULT_MODEL};

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// What is sent as `model`: `claude-opus-5-5`.
    pub id: String,
    /// `Opus 5.5`.
    pub name: String,
    /// The effort levels it accepts; empty when it has none, or the service does not say.
    pub efforts: Vec<String>,
}

impl ModelInfo {
    /// A model known only by its ID.
    pub fn unlisted(id: &str) -> Self {
        Self {
            id: id.into(),
            name: id.into(),
            efforts: Vec::new(),
        }
    }

    pub fn accepts_effort(&self, effort: &str) -> bool {
        self.efforts.is_empty() || self.efforts.iter().any(|e| e == effort)
    }
}

/// Shown until the service answers, or if it does not.
pub fn fallback() -> Vec<ModelInfo> {
    [
        (DEFAULT_MODEL, "Opus 5.5"),
        ("claude-sonnet-5-5", "Sonnet 5.5"),
        ("claude-haiku-5-5", "Haiku 5.5"),
    ]
    .map(|(id, name)| ModelInfo {
        name: name.into(),
        ..ModelInfo::unlisted(id)
    })
    .to_vec()
}

/// Asks the configured service; never an empty list.
pub async fn list(config: &AgentConfig) -> Result<Vec<ModelInfo>> {
    let asked = async {
        match config.backend {
            Backend::ClaudeCode => cli::models().await.map(|answer| from_cli(&answer)),
            Backend::Anthropic => from_api(config).await,
        }
    };
    let models = tokio::time::timeout(TIMEOUT, asked)
        .await
        .map_err(|_| anyhow!("sem resposta em {} s", TIMEOUT.as_secs()))??;
    if models.is_empty() {
        bail!("{} não informou nenhum modelo", config.service());
    }
    Ok(models)
}

/// The model to use when the chosen one is not in the list: the app's default, else the newest
/// Opus (both services list the newest first), else the first.
pub fn preferred(models: &[ModelInfo]) -> Option<&ModelInfo> {
    models
        .iter()
        .find(|m| m.id == DEFAULT_MODEL)
        .or_else(|| models.iter().find(|m| m.id.starts_with("claude-opus")))
        .or_else(|| models.first())
}

/// The CLI lists aliases (`opus`, and `default` for the recommended one) with the model each
/// stands for, then older models by ID. The app shows and sends the model itself, once.
fn from_cli(models: &Value) -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = Vec::new();
    for m in models.as_array().into_iter().flatten() {
        let Some(value) = m["value"].as_str() else { continue };
        // Older CLIs do not say what `default` stands for; it is among the others anyway.
        if value == "default" {
            continue;
        }
        let id = m["resolvedModel"].as_str().unwrap_or(value);
        if out.iter().any(|known| known.id == id) {
            continue;
        }
        out.push(ModelInfo {
            id: id.into(),
            name: m["displayName"].as_str().unwrap_or(id).into(),
            efforts: strings(&m["supportedEffortLevels"]),
        });
    }
    out
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

async fn from_api(config: &AgentConfig) -> Result<Vec<ModelInfo>> {
    let Some(key) = &config.api_key else {
        bail!("falta a chave da API");
    };
    let url = format!("{}/v1/models?limit=1000", config.base_url.trim_end_matches('/'));
    let resp = reqwest::Client::new()
        .get(url)
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await?
        .error_for_status()?;
    Ok(parse_api(&resp.json::<Value>().await?))
}

fn parse_api(answer: &Value) -> Vec<ModelInfo> {
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let name = m["display_name"].as_str().unwrap_or(id);
            let levels = m["capabilities"]["effort"].as_object();
            Some(ModelInfo {
                id: id.into(),
                name: name.strip_prefix("Claude ").unwrap_or(name).into(),
                // Next to the levels there is `supported`, a plain boolean.
                efforts: levels
                    .into_iter()
                    .flatten()
                    .filter(|(_, level)| level["supported"] == true)
                    .map(|(name, _)| name.clone())
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cli_aliases_become_the_models_they_stand_for() {
        // As Claude Code 2.1.356 answers, shortened.
        let models = from_cli(&json!([
            { "value": "default", "resolvedModel": "claude-opus-5-6", "displayName": "Default (recommended)" },
            { "value": "opus", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6", "supportedEffortLevels": ["low", "max"] },
            { "value": "claude-opus-5-6", "resolvedModel": "claude-opus-5-6", "displayName": "Opus 5.6" },
            { "value": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5" },
        ]));
        assert_eq!(models.len(), 2);
        assert_eq!((models[0].id.as_str(), models[0].name.as_str()), ("claude-opus-5-6", "Opus 5.6"));
        assert!(models[0].accepts_effort("max") && !models[0].accepts_effort("xhigh"));
        assert_eq!(models[1].id, "claude-haiku-4-5-20251001");
        assert_eq!(preferred(&models).unwrap().id, "claude-opus-5-6");
        assert!(from_cli(&Value::Null).is_empty());
    }

    #[test]
    fn api_models_carry_their_effort_levels() {
        let models = parse_api(&json!({ "data": [
            { "id": "claude-fable-5-2", "display_name": "Claude Fable 5.2" },
            { "id": DEFAULT_MODEL, "display_name": "Claude Opus 5.5", "capabilities": { "effort": {
                "supported": true, "low": { "supported": true }, "xhigh": { "supported": false }
            } } },
        ] }));
        assert_eq!(models[0].name, "Fable 5.2");
        assert_eq!(models[1].efforts, ["low"]);
        assert_eq!(preferred(&models).unwrap().id, DEFAULT_MODEL);
    }

    #[test]
    fn the_fallback_has_the_default() {
        assert_eq!(preferred(&fallback()).unwrap().id, DEFAULT_MODEL);
    }
}
