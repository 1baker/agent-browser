use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Deserializer};

use crate::{RuleConfig, FAILED};

pub(super) fn deserialize_sets<'de, D>(deserializer: D) -> Result<Option<Vec<SetConfig>>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetConfig {
    pub name: String,
    #[serde(default = "super::enabled_by_default")]
    pub enabled: bool,
    pub scope: Option<ScopeConfig>,
    pub rules: Vec<RuleConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopeConfig {
    url: Option<MatcherConfig>,
    title: Option<MatcherConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatcherConfig {
    value: String,
    #[serde(default)]
    mode: MatchMode,
    #[serde(default)]
    match_case: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MatchMode {
    #[default]
    Simple,
    Regex,
}

/// Fresh top-level page facts. An absent field cannot rule out a set.
#[derive(Clone, Copy, Default)]
pub struct PageContext<'a> {
    pub url: Option<&'a str>,
    pub title: Option<&'a str>,
}

#[derive(Default)]
pub(super) struct Scope {
    url: Option<Regex>,
    title: Option<Regex>,
}

impl Scope {
    pub fn compile(config: Option<ScopeConfig>) -> Result<Self, &'static str> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        Ok(Self {
            url: MatcherConfig::compile(config.url)?,
            title: MatcherConfig::compile(config.title)?,
        })
    }

    pub fn is_scoped(&self) -> bool {
        self.url.is_some() || self.title.is_some()
    }

    pub fn applies(&self, page: PageContext<'_>) -> bool {
        [
            (self.url.as_ref(), page.url),
            (self.title.as_ref(), page.title),
        ]
        .into_iter()
        .all(|(matcher, field)| {
            matcher
                .zip(field)
                .is_none_or(|(matcher, field)| matcher.is_match(field))
        })
    }
}

impl MatcherConfig {
    fn compile(config: Option<Self>) -> Result<Option<Regex>, &'static str> {
        let Some(config) = config.filter(|config| !config.value.trim().is_empty()) else {
            return Ok(None);
        };
        let pattern = match config.mode {
            MatchMode::Simple => regex::escape(&config.value),
            MatchMode::Regex => config.value,
        };
        RegexBuilder::new(&pattern)
            .case_insensitive(!config.match_case)
            .build()
            .map(Some)
            .map_err(|_| FAILED)
    }
}
