//! Translate persisted metadata-source settings into validated provider inputs.
//! This module has no scan lifecycle, AppState, or HTTP handler dependencies.

use std::time::{Duration, SystemTime};

use crate::config::{MetadataSourceConfig, ServerConfig};
use crate::external::{self, ExternalConfig, ExternalSource, Provider};

pub(crate) fn external_config_from_settings(config: &ServerConfig) -> Option<ExternalConfig> {
    let timeout = Duration::from_secs(config.external_metadata_timeout_secs.max(1));
    let sources: Vec<_> = config
        .external_metadata_sources
        .iter()
        .filter(|source| source.enabled)
        .filter_map(|source| {
            // Incomplete persisted settings are skipped when assembling the runtime providers.
            let input = ProviderInput::validate(source.provider, &source.api_key, &source.user_agent).ok()?;
            Some(input.external_source(timeout))
        })
        .collect();

    (!sources.is_empty()).then_some(ExternalConfig { sources })
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SourceInputError {
    #[error("unsupported provider")]
    UnsupportedProvider,
    #[error("api key is required")]
    MissingApiKey,
    #[error("user agent is required")]
    MissingUserAgent,
}

pub(crate) enum ProviderInput<'a> {
    TheAudioDb { api_key: &'a str },
    MusicBrainz { user_agent: &'a str },
}

impl<'a> ProviderInput<'a> {
    pub(crate) fn parse(name: &str, api_key: &'a str, user_agent: &'a str) -> Result<Self, SourceInputError> {
        let provider = external::provider_from_str(name).ok_or(SourceInputError::UnsupportedProvider)?;
        Self::validate(provider, api_key, user_agent)
    }

    fn validate(provider: Provider, api_key: &'a str, user_agent: &'a str) -> Result<Self, SourceInputError> {
        match provider {
            Provider::TheAudioDb => {
                let api_key = api_key.trim();
                if api_key.is_empty() {
                    return Err(SourceInputError::MissingApiKey);
                }

                Ok(Self::TheAudioDb { api_key })
            }
            Provider::MusicBrainz => {
                let user_agent = user_agent.trim();
                if user_agent.is_empty() {
                    return Err(SourceInputError::MissingUserAgent);
                }

                Ok(Self::MusicBrainz { user_agent })
            }
        }
    }

    fn fields(self) -> (Provider, Option<&'a str>, Option<&'a str>) {
        match self {
            Self::TheAudioDb { api_key } => (Provider::TheAudioDb, Some(api_key), None),
            Self::MusicBrainz { user_agent } => (Provider::MusicBrainz, None, Some(user_agent)),
        }
    }

    pub(crate) fn apply_to(self, config: &mut MetadataSourceConfig) {
        let (provider, api_key, user_agent) = self.fields();
        config.provider = provider;
        config.api_key = api_key.unwrap_or_default().to_owned();
        config.user_agent = user_agent.unwrap_or_default().to_owned();
    }

    pub(crate) fn external_source(self, timeout: Duration) -> ExternalSource {
        let (provider, api_key, user_agent) = self.fields();
        ExternalSource {
            provider,
            api_key: api_key.map(str::to_owned),
            user_agent: user_agent.map(str::to_owned),
            timeout,
        }
    }
}

pub(crate) fn new_source_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("src-{}", nanos)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{external_config_from_settings, ProviderInput, SourceInputError};
    use crate::config::{MetadataSourceConfig, ServerConfig};
    use crate::external::Provider;

    #[test]
    fn metadata_source_aliases_and_validation_preserve_errors_and_provider_fields() {
        let mut source = MetadataSourceConfig::default();
        ProviderInput::parse(" MB ", "ignored", " client/1 ").unwrap().apply_to(&mut source);
        assert_eq!(source.provider, Provider::MusicBrainz);
        assert_eq!((source.api_key.as_str(), source.user_agent.as_str()), ("", "client/1"));
        ProviderInput::parse(" audio_db ", " key ", "ignored").unwrap().apply_to(&mut source);
        assert_eq!(source.provider, Provider::TheAudioDb);
        assert_eq!((source.api_key.as_str(), source.user_agent.as_str()), ("key", ""));
        assert!(matches!(
            ProviderInput::parse("unknown", "", ""),
            Err(SourceInputError::UnsupportedProvider)
        ));
        assert!(matches!(
            ProviderInput::parse("audio_db", " ", "agent"),
            Err(SourceInputError::MissingApiKey)
        ));
        assert!(matches!(ProviderInput::parse("mb", "key", " "), Err(SourceInputError::MissingUserAgent)));
    }

    #[test]
    fn metadata_source_mapping_preserves_order_trims_fields_and_clamps_timeout() {
        let config = ServerConfig {
            external_metadata_timeout_secs: 0,
            external_metadata_sources: vec![
                MetadataSourceConfig {
                    provider: Provider::MusicBrainz,
                    user_agent: " first/1 ".to_string(),
                    api_key: "ignored".to_string(),
                    ..MetadataSourceConfig::default()
                },
                MetadataSourceConfig {
                    enabled: false,
                    api_key: "disabled".to_string(),
                    ..MetadataSourceConfig::default()
                },
                MetadataSourceConfig::default(),
                MetadataSourceConfig {
                    api_key: " second ".to_string(),
                    user_agent: "ignored".to_string(),
                    ..MetadataSourceConfig::default()
                },
                MetadataSourceConfig {
                    provider: Provider::MusicBrainz,
                    user_agent: " ".to_string(),
                    ..MetadataSourceConfig::default()
                },
            ],
            ..ServerConfig::default()
        };
        let mapped = external_config_from_settings(&config).unwrap();
        assert_eq!(mapped.sources.len(), 2);
        assert!(matches!(mapped.sources[0].provider, Provider::MusicBrainz));
        assert_eq!(mapped.sources[0].user_agent.as_deref(), Some("first/1"));
        assert_eq!(mapped.sources[0].api_key, None);
        assert!(matches!(mapped.sources[1].provider, Provider::TheAudioDb));
        assert_eq!(mapped.sources[1].api_key.as_deref(), Some("second"));
        assert_eq!(mapped.sources[1].user_agent, None);
        assert!(mapped.sources.iter().all(|source| source.timeout == Duration::from_secs(1)));
    }

    #[test]
    fn metadata_source_mapping_returns_none_without_enabled_valid_sources() {
        assert!(external_config_from_settings(&ServerConfig::default()).is_none());
        let config = ServerConfig {
            external_metadata_sources: vec![MetadataSourceConfig {
                enabled: false,
                api_key: "key".to_string(),
                ..MetadataSourceConfig::default()
            }],
            ..ServerConfig::default()
        };
        assert!(external_config_from_settings(&config).is_none());
    }
}
