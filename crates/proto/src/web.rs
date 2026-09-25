use serde::Deserialize;

use crate::{ProtoError, SecretString};

/// Supported external search backends for the `web_search` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchProvider {
    Brave,
    Tavily,
    Searxng,
}

impl WebSearchProvider {
    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "brave" => Ok(Self::Brave),
            "tavily" => Ok(Self::Tavily),
            "searxng" => Ok(Self::Searxng),
            _ => Err(ProtoError::InvalidConfig {
                field: "web_search.provider",
                reason: "expected one of `brave`, `tavily`, or `searxng`",
            }),
        }
    }

    #[must_use]
    pub const fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::Brave => Some("https://api.search.brave.com/res/v1/web/search"),
            Self::Tavily => Some("https://api.tavily.com/search"),
            Self::Searxng => None,
        }
    }
}

/// Partial `[web_search]` table in `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchConfigLayer {
    pub provider: Option<WebSearchProvider>,
    pub endpoint: Option<String>,
    pub api_key: Option<SecretString>,
}

/// Validated `web_search` backend configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchConfig {
    pub provider: WebSearchProvider,
    pub endpoint: String,
    pub api_key: Option<SecretString>,
}

impl WebSearchConfigLayer {
    pub(crate) fn merge_into(self, target: &mut Self) {
        if self.provider.is_some() {
            target.provider = self.provider;
        }
        if self.endpoint.is_some() {
            target.endpoint = self.endpoint;
        }
        if self.api_key.is_some() {
            target.api_key = self.api_key;
        }
    }

    pub(crate) fn resolve(self) -> Result<Option<WebSearchConfig>, ProtoError> {
        let Some(provider) = self.provider else {
            return Ok(None);
        };
        let endpoint = match self
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ep) => ep.trim_end_matches('/').to_string(),
            None => match provider.default_endpoint() {
                Some(default) => default.to_string(),
                None => {
                    return Err(ProtoError::InvalidConfig {
                        field: "web_search.endpoint",
                        reason: "endpoint is required for `searxng` web_search provider",
                    });
                }
            },
        };
        if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
            return Err(ProtoError::InvalidConfig {
                field: "web_search.endpoint",
                reason: "must start with `http://` or `https://`",
            });
        }
        Ok(Some(WebSearchConfig {
            provider,
            endpoint,
            api_key: self.api_key,
        }))
    }
}
