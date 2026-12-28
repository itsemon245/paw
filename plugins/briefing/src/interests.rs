use std::fs;
use std::path::Path;

use paw_core::PluginError;
use serde::{Deserialize, Serialize};

use crate::feeds::FeedItem;

/// Personal interest profile loaded from `memory/interests.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterestProfile {
    pub high_priority: Vec<String>,
    pub topics: Vec<String>,
    pub muted: Vec<String>,
}

/// Feed item annotated with deterministic relevance score and matched keywords.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankedFeedItem {
    pub item: FeedItem,
    pub score: i32,
    pub matched_interests: Vec<String>,
}

impl InterestProfile {
    /// Load `interests.md` if present; returns an empty profile when the file does not exist yet.
    pub fn load_from_path(path: &Path) -> Result<Self, PluginError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(|err| {
            PluginError::Execution(format!(
                "failed reading interests profile `{}`: {err}",
                path.display()
            ))
        })?;
        Ok(Self::parse_markdown(&raw))
    }

    /// Parse Markdown headings and bullet items into high-priority, regular, and muted keywords.
    ///
    /// Ignores `<!-- paw:managed:start -->`..`<!-- paw:managed:end -->` memory projection blocks
    /// so exported semantic facts never collide with `## Muted` or keyword lists.
    pub fn parse_markdown(markdown: &str) -> Self {
        #[derive(Clone, Copy)]
        enum Section {
            Topics,
            HighPriority,
            Muted,
        }

        let mut section = Section::Topics;
        let mut profile = Self::default();
        let mut in_managed_block = false;

        for raw_line in markdown.lines() {
            let line = raw_line.trim();
            if line.contains("<!-- paw:managed:start -->") {
                in_managed_block = true;
                continue;
            }
            if line.contains("<!-- paw:managed:end -->") {
                in_managed_block = false;
                continue;
            }
            if in_managed_block || line.is_empty() {
                continue;
            }
            if let Some(heading) = line.strip_prefix('#') {
                let title = heading.trim_start_matches('#').trim().to_ascii_lowercase();
                if title.contains("mute") || title.contains("exclude") || title.contains("ignore") {
                    section = Section::Muted;
                } else if title.contains("high")
                    || title.contains("priority")
                    || title.contains("focus")
                {
                    section = Section::HighPriority;
                } else {
                    section = Section::Topics;
                }
                continue;
            }

            let bullet = line
                .strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .map(str::trim);
            let Some(entry) = bullet else {
                continue;
            };
            // Allow comma-separated keywords on a single bullet (e.g. "- rust, wayland, hyprland").
            for token in entry.split(',') {
                let normalized = token.trim().trim_matches('`').to_ascii_lowercase();
                if normalized.is_empty() {
                    continue;
                }
                match section {
                    Section::HighPriority => profile.high_priority.push(normalized),
                    Section::Topics => profile.topics.push(normalized),
                    Section::Muted => profile.muted.push(normalized),
                }
            }
        }

        profile.high_priority.sort();
        profile.high_priority.dedup();
        profile.topics.sort();
        profile.topics.dedup();
        profile.muted.sort();
        profile.muted.dedup();
        profile
    }

    pub fn is_empty(&self) -> bool {
        self.high_priority.is_empty() && self.topics.is_empty() && self.muted.is_empty()
    }

    /// Filter out muted items, score against personal interests, and sort deterministically.
    pub fn rank_and_filter(&self, items: Vec<FeedItem>, max_items: usize) -> Vec<RankedFeedItem> {
        let mut ranked = Vec::new();
        for item in items {
            let haystack = format!("{} {}", item.title, item.summary).to_ascii_lowercase();
            if self
                .muted
                .iter()
                .any(|kw| !kw.is_empty() && haystack.contains(kw.as_str()))
            {
                continue;
            }

            let mut score = 0_i32;
            let mut matched = Vec::new();
            for kw in &self.high_priority {
                if haystack.contains(kw.as_str()) {
                    score += 3;
                    matched.push(kw.clone());
                }
            }
            for kw in &self.topics {
                if haystack.contains(kw.as_str()) {
                    score += 1;
                    matched.push(kw.clone());
                }
            }
            matched.sort();
            matched.dedup();

            // When an interest profile has positive keywords, keep matching items first; if no
            // positive keywords exist, retain all non-muted items with neutral score 0.
            if (!self.high_priority.is_empty() || !self.topics.is_empty()) && score == 0 {
                continue;
            }

            ranked.push(RankedFeedItem {
                item,
                score,
                matched_interests: matched,
            });
        }

        ranked.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.item.source.cmp(&b.item.source))
                .then_with(|| a.item.title.cmp(&b.item.title))
        });
        ranked.truncate(max_items);
        ranked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_markdown_ignores_paw_managed_projection_block_after_muted_section() {
        let md = "# Interests\n\n## High Priority\n- rust, wayland\n\n## Muted\n- crypto\n\n<!-- paw:managed:start -->\n- **topics**: rust, wayland\n- **editor**: neovim\n<!-- paw:managed:end -->\n";
        let profile = InterestProfile::parse_markdown(md);
        assert_eq!(profile.high_priority, vec!["rust", "wayland"]);
        assert_eq!(profile.muted, vec!["crypto"]);
        assert_eq!(profile.topics, Vec::<String>::new());
    }
}
