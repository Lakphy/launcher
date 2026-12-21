//! Daemon-only provider discovery layered over shared protocol models.

use std::path::Path;

pub use launcher_protocol::model::*;

pub fn provider_probe(provider: ProviderKind, binary_override: Option<&str>) -> ProviderProbe {
    probe_with_instance(provider, binary_override).0
}

fn probe_with_instance(
    provider: ProviderKind,
    binary_override: Option<&str>,
) -> (ProviderProbe, Option<crate::provider_instance::Instance>) {
    let path = crate::provider_instance::configured_executable(provider, binary_override);
    let instance = path
        .as_deref()
        .map(|binary| crate::provider_instance::Instance::resolve(provider, binary));
    let probe = ProviderProbe {
        provider,
        installed: path.is_some(),
        instance_id: instance.as_ref().map(|i| i.id.clone()),
        catalog_source: Some(CatalogSource::BuiltIn),
        path,
        models: crate::model_catalog::fallback_models(provider),
        agent_presets: crate::model_catalog::fallback_agent_presets(provider),
    };
    (probe, instance)
}

/// Detect a provider and hydrate its catalog from the daemon-owned cache.
///
/// This is the fast half of stale-while-revalidate: clients can render the
/// last successful catalog immediately, then request live discovery to replace
/// it. Cache I/O stays in the daemon instead of leaking host filesystem access
/// into desktop or Web clients.
pub fn cached_provider_probe(
    provider: ProviderKind,
    binary_override: Option<&str>,
) -> ProviderProbe {
    let (probe, instance) = probe_with_instance(provider, binary_override);
    let cached = instance
        .as_ref()
        .and_then(|i| crate::model_catalog::cached_models(provider, i));
    apply_cached_models(probe, cached)
}

fn apply_cached_models(
    mut probe: ProviderProbe,
    cached_models: Option<Vec<ProviderModel>>,
) -> ProviderProbe {
    if probe.provider.supports_model_discovery()
        && let Some(models) = cached_models
    {
        probe.models = models;
        probe.catalog_source = Some(CatalogSource::Cached);
    }
    probe
}

pub fn discover_provider_models(mut probe: ProviderProbe) -> ProviderProbe {
    if probe.provider.supports_model_discovery()
        && let Some(path) = probe.path.as_deref()
    {
        let (models, agent_presets, instance) =
            crate::model_catalog::discover_live_catalog(probe.provider, path);
        probe.instance_id = Some(instance.id.clone());
        probe.agent_presets = agent_presets;
        if let Some(models) = models {
            probe.models = models;
            probe.catalog_source = Some(CatalogSource::Live);
        } else {
            // A caller can pass a previously hydrated probe. Its model list
            // belongs to the old profile or catalog revision.
            probe.models = crate::model_catalog::fallback_models(probe.provider);
            probe.catalog_source = Some(CatalogSource::BuiltIn);
            let cached = crate::model_catalog::cached_models(probe.provider, &instance);
            probe = apply_cached_models(probe, cached);
        }
    }
    probe
}

/// Run `<cli> --version` on the daemon host and extract its first version-like
/// token. Provider CLIs decorate this output differently, so clients receive a
/// normalized value rather than subprocess output.
pub fn probe_provider_version(binary: &Path) -> Option<String> {
    let mut command = crate::command_env::command(binary);
    let output = crate::command_env::run_capture(
        command.arg("--version"),
        std::time::Duration::from_secs(8),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_cli_version(&combined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_discovery_cannot_relabel_a_previous_accounts_cached_models() {
        let provider = ProviderKind::Grok;
        let missing = std::env::temp_dir().join(format!("missing-{}", uuid::Uuid::new_v4()));
        let probe = discover_provider_models(ProviderProbe {
            provider,
            installed: true,
            instance_id: Some("old".into()),
            catalog_source: Some(CatalogSource::Cached),
            path: Some(missing),
            models: vec![ProviderModel::new("private", "Previous profile")],
            agent_presets: Vec::new(),
        });
        assert_eq!(probe.catalog_source, Some(CatalogSource::BuiltIn));
        assert_ne!(probe.instance_id.as_deref(), Some("old"));
        assert!(!probe.models.iter().any(|model| model.id == "private"));
    }

    #[test]
    fn cached_catalog_replaces_fallback_before_live_discovery() {
        let probe = ProviderProbe {
            provider: ProviderKind::Codex,
            installed: true,
            instance_id: None,
            catalog_source: None,
            path: Some("/usr/bin/codex".into()),
            models: crate::model_catalog::fallback_models(ProviderKind::Codex),
            agent_presets: Vec::new(),
        };
        let cached = vec![ProviderModel::new("cached-model", "Cached model").default()];

        let probe = apply_cached_models(probe, Some(cached));

        assert_eq!(probe.catalog_source, Some(CatalogSource::Cached));
        assert_eq!(probe.models.len(), 1);
        assert_eq!(probe.models[0].id, "cached-model");
    }
}
