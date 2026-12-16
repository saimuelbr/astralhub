use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use astral_core::config::{HubConfig, ProviderId};
use astral_core::types::ModelInfo;

use crate::ProviderError;

pub const PROVIDER_ORDER: [ProviderId; 7] = [
    ProviderId::OpenCode,
    ProviderId::TokenHarbor,
    ProviderId::Nvidia,
    ProviderId::Sandbase,
    ProviderId::TokenRouter,
    ProviderId::Numes,
    ProviderId::Ccode,
];

pub fn provider_base(id: ProviderId, config: &HubConfig) -> String {
    let configured = &config.providers.get(id).base_url;
    if !configured.is_empty() {
        return configured.clone();
    }
    id.default_base().to_string()
}

/// provider used for a bare model id when the live catalogs cannot decide.
pub fn default_provider(config: &HubConfig) -> ProviderId {
    PROVIDER_ORDER
        .into_iter()
        .find(|id| {
            config
                .accounts
                .iter()
                .any(|account| account.enabled && account.provider == *id)
        })
        .unwrap_or(ProviderId::OpenCode)
}

pub fn resolve_model(
    requested: &str,
    aliases: &BTreeMap<String, String>,
) -> Result<(ProviderId, String), ProviderError> {
    resolve_inner(requested, aliases, 0)
}

fn resolve_inner(
    requested: &str,
    aliases: &BTreeMap<String, String>,
    depth: usize,
) -> Result<(ProviderId, String), ProviderError> {
    if requested.trim().is_empty() {
        return Err(ProviderError::MissingModel);
    }
    if depth < 8 {
        if let Some(alias) = aliases.get(requested) {
            return resolve_inner(alias, aliases, depth + 1);
        }
    }
    if let Some((prefix, rest)) = requested.split_once('/') {
        if let Ok(id) = prefix.parse::<ProviderId>() {
            return Ok((id, rest.to_string()));
        }
    }
    Ok((ProviderId::OpenCode, requested.to_string()))
}

/// resolve to provider candidates in priority order: a namespaced id targets one, a bare id spans all.
pub fn resolve_candidates(
    requested: &str,
    config: &HubConfig,
) -> Result<Vec<(ProviderId, String)>, ProviderError> {
    if requested.trim().is_empty() {
        return Err(ProviderError::MissingModel);
    }
    if requested.contains('/') {
        return Ok(vec![resolve_model(requested, &config.aliases)?]);
    }
    let resolved = resolve_model(requested, &config.aliases)?;
    Ok(PROVIDER_ORDER
        .into_iter()
        .map(|id| (id, resolved.1.clone()))
        .collect())
}

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub at: i64,
    pub models: Vec<ModelInfo>,
}

#[derive(Debug, Default)]
pub struct ModelCatalog {
    entries: Mutex<HashMap<ProviderId, CatalogEntry>>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl ModelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: ProviderId) -> Vec<ModelInfo> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .map(|entry| entry.models.clone())
            .unwrap_or_default()
    }

    pub fn updated_at(&self, id: ProviderId) -> i64 {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .map(|entry| entry.at)
            .unwrap_or(0)
    }

    pub fn set(&self, id: ProviderId, models: Vec<ModelInfo>) {
        let mut seen = std::collections::BTreeSet::new();
        let models = models
            .into_iter()
            .filter(|model| !model.id.is_empty() && seen.insert(model.id.clone()))
            .collect();
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                id,
                CatalogEntry {
                    at: now_ms(),
                    models,
                },
            );
    }

    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub fn aggregate(&self, _config: &HubConfig) -> Vec<ModelInfo> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for id in PROVIDER_ORDER {
            let prefix = format!("{}/", id.as_str());
            for model in self.get(id) {
                if seen.insert(model.id.clone()) {
                    out.push(model.clone());
                }
                // namespaced alias only for ids without a slash; avoids double-prefixing.
                if !model.id.contains('/') {
                    let namespaced = format!("{prefix}{}", model.id);
                    if seen.insert(namespaced.clone()) {
                        let mut copy = model;
                        copy.id = namespaced;
                        out.push(copy);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_prefixes_resolve() {
        let mut aliases = BTreeMap::new();
        aliases.insert("fast".to_string(), "opencode/muse".to_string());
        assert_eq!(
            resolve_model("fast", &aliases).unwrap(),
            (ProviderId::OpenCode, "muse".to_string())
        );
        assert_eq!(
            resolve_model("opencode/grok", &aliases).unwrap(),
            (ProviderId::OpenCode, "grok".to_string())
        );
    }

    #[test]
    fn bare_ids_span_every_provider() {
        let config = HubConfig::default();
        let candidates = resolve_candidates("solar-mini-4", &config).unwrap();
        assert_eq!(candidates.len(), PROVIDER_ORDER.len());
        assert_eq!(
            candidates[0],
            (ProviderId::OpenCode, "solar-mini-4".to_string())
        );
        assert_eq!(
            resolve_candidates("opencode/grok", &config).unwrap(),
            vec![(ProviderId::OpenCode, "grok".to_string())]
        );
        assert_eq!(
            resolve_candidates("nvidia/meta/llama", &config).unwrap(),
            vec![(ProviderId::Nvidia, "meta/llama".to_string())]
        );
    }

    #[test]
    fn catalog_aggregates_namespaced_entries() {
        let catalog = ModelCatalog::new();
        catalog.set(
            ProviderId::OpenCode,
            vec![ModelInfo {
                id: "grok".to_string(),
                object: "model".to_string(),
                owned_by: "opencode".to_string(),
                provider: ProviderId::OpenCode,
                name: Some("Grok".to_string()),
                context_window: Some(1),
                max_output_tokens: None,
                free: Some(true),
                tier: None,
                pricing: None,
                api: None,
            }],
        );
        let config = HubConfig::default();
        let models = catalog.aggregate(&config);
        assert!(models.iter().any(|model| model.id == "grok"));
        assert!(models.iter().any(|model| model.id == "opencode/grok"));
    }
}
