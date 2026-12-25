//! Reference plugin: scheduled personalized briefings (RSS/Atom/HN/GitHub feeds).
//! Depends only on `paw-core` to keep plugins strictly decoupled from the runtime.

pub mod feeds;
pub mod interests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use paw_core::{
    NativePlugin, PluginCronSpec, PluginDescriptor, PluginError, RiskTier, SeenItemStore, Tool,
    ToolSpec, expand_tilde,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

pub use feeds::{FeedFetcher, FeedItem, FeedKind, FeedSourceConfig, HttpFeedFetcher, parse_feed};
pub use interests::{InterestProfile, RankedFeedItem};

/// Typed configuration deserialized from `[plugins.settings.briefing]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BriefingConfig {
    #[serde(default)]
    pub feeds: Vec<FeedSourceConfig>,
    #[serde(default = "default_schedules")]
    pub schedules: Vec<String>,
    #[serde(default)]
    pub interests_path: Option<String>,
    #[serde(default = "default_max_items")]
    pub max_items: usize,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl Default for BriefingConfig {
    fn default() -> Self {
        Self {
            feeds: Vec::new(),
            schedules: default_schedules(),
            interests_path: None,
            max_items: default_max_items(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

impl BriefingConfig {
    pub fn from_toml_value(value: Option<&toml::Value>) -> Result<Self, PluginError> {
        match value {
            Some(val) => val.clone().try_into().map_err(|err| {
                PluginError::Configuration(format!("invalid briefing config: {err}"))
            }),
            None => Ok(Self::default()),
        }
    }

    pub fn resolved_interests_path(&self, state_dir: &Path) -> PathBuf {
        self.interests_path.as_deref().map_or_else(
            || state_dir.join("memory").join("interests.md"),
            |raw| PathBuf::from(expand_tilde(raw)),
        )
    }
}

/// Output produced by running a personalized briefing cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BriefingDigest {
    pub items: Vec<RankedFeedItem>,
    pub fetched_total: usize,
    pub skipped_seen: usize,
    pub feed_errors: Vec<String>,
    pub markdown: String,
}

/// Static plugin metadata for zero-config introspection.
pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: "briefing".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Scheduled personalized intelligence briefings from configured feeds".into(),
        tools: vec![fetch_digest_tool_spec(), mark_seen_tool_spec()],
    }
}

/// Decoupled native plugin providing RSS/Atom/HN/GitHub briefing tools and cron triggers.
pub struct BriefingPlugin {
    config: BriefingConfig,
    state_dir: PathBuf,
    fetcher: Arc<dyn FeedFetcher>,
    seen_store: Arc<dyn SeenItemStore>,
}

impl BriefingPlugin {
    pub fn new(
        config: BriefingConfig,
        state_dir: PathBuf,
        seen_store: Arc<dyn SeenItemStore>,
    ) -> Result<Self, PluginError> {
        let fetcher = Arc::new(HttpFeedFetcher::new(Duration::from_secs(
            config.timeout_secs.max(1),
        ))?);
        Ok(Self::with_fetcher(config, state_dir, fetcher, seen_store))
    }

    pub fn with_fetcher(
        config: BriefingConfig,
        state_dir: PathBuf,
        fetcher: Arc<dyn FeedFetcher>,
        seen_store: Arc<dyn SeenItemStore>,
    ) -> Self {
        Self {
            config,
            state_dir,
            fetcher,
            seen_store,
        }
    }

    /// Fetch, deduplicate (read-only), filter, and rank unseen feed items without marking them seen.
    pub async fn collect_unseen_digest(
        &self,
        source_filter: Option<&str>,
    ) -> Result<BriefingDigest, PluginError> {
        let interests_path = self.config.resolved_interests_path(&self.state_dir);
        let profile = InterestProfile::load_from_path(&interests_path)?;

        let mut unseen = Vec::new();
        let mut fetched_total = 0_usize;
        let mut skipped_seen = 0_usize;
        let mut feed_errors = Vec::new();

        for feed in &self.config.feeds {
            if let Some(filter) = source_filter
                && feed.name != filter
            {
                continue;
            }
            match self.fetcher.fetch(feed).await {
                Ok(raw) => match parse_feed(feed, &raw) {
                    Ok(parsed_items) => {
                        fetched_total += parsed_items.len();
                        for item in parsed_items {
                            if self
                                .seen_store
                                .is_seen(&item.namespace, &item.item_key)
                                .await?
                            {
                                skipped_seen += 1;
                                continue;
                            }
                            unseen.push(item);
                        }
                    }
                    Err(err) => {
                        warn!(feed = %feed.name, error = %err, "briefing feed parse failed");
                        feed_errors.push(format!("{}: {err}", feed.name));
                    }
                },
                Err(err) => {
                    warn!(feed = %feed.name, error = %err, "briefing feed fetch failed");
                    feed_errors.push(format!("{}: {err}", feed.name));
                }
            }
        }

        let ranked = profile.rank_and_filter(unseen, self.config.max_items.max(1));
        let markdown = render_digest_markdown(&ranked);
        Ok(BriefingDigest {
            items: ranked,
            fetched_total,
            skipped_seen,
            feed_errors,
            markdown,
        })
    }

    /// Execute a full scheduled or `/brief` cycle: fetch, filter, rank, and mark delivered items seen.
    pub async fn run_briefing(&self, now: DateTime<Utc>) -> Result<BriefingDigest, PluginError> {
        let digest = self.collect_unseen_digest(None).await?;
        for entry in &digest.items {
            let _ = self
                .seen_store
                .mark_seen(&entry.item.namespace, &entry.item.item_key, now)
                .await?;
        }
        info!(
            fetched = digest.fetched_total,
            skipped_seen = digest.skipped_seen,
            selected = digest.items.len(),
            "generated personalized briefing digest"
        );
        Ok(digest)
    }
}

impl NativePlugin for BriefingPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![
            Arc::new(FetchDigestTool {
                config: self.config.clone(),
                state_dir: self.state_dir.clone(),
                fetcher: Arc::clone(&self.fetcher),
                seen_store: Arc::clone(&self.seen_store),
            }),
            Arc::new(MarkSeenTool {
                seen_store: Arc::clone(&self.seen_store),
            }),
        ]
    }

    fn cron_specs(&self) -> Vec<PluginCronSpec> {
        self.config
            .schedules
            .iter()
            .enumerate()
            .map(|(idx, expr)| PluginCronSpec {
                name: format!("briefing_{idx}"),
                event_kind: "briefing.run".into(),
                expression: expr.clone(),
                payload: json!({ "schedule_index": idx }),
            })
            .collect()
    }
}

struct FetchDigestTool {
    config: BriefingConfig,
    state_dir: PathBuf,
    fetcher: Arc<dyn FeedFetcher>,
    seen_store: Arc<dyn SeenItemStore>,
}

#[async_trait]
impl Tool for FetchDigestTool {
    fn spec(&self) -> ToolSpec {
        fetch_digest_tool_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let source_filter = args.get("source").and_then(Value::as_str);
        let plugin = BriefingPlugin::with_fetcher(
            self.config.clone(),
            self.state_dir.clone(),
            Arc::clone(&self.fetcher),
            Arc::clone(&self.seen_store),
        );
        let digest = plugin.collect_unseen_digest(source_filter).await?;
        serde_json::to_string(&digest)
            .map_err(|err| PluginError::Execution(format!("failed serializing digest: {err}")))
    }
}

struct MarkSeenTool {
    seen_store: Arc<dyn SeenItemStore>,
}

#[derive(Debug, Deserialize)]
struct MarkSeenArgs {
    items: Vec<SeenItemInput>,
}

#[derive(Debug, Deserialize)]
struct SeenItemInput {
    namespace: String,
    item_key: String,
}

#[async_trait]
impl Tool for MarkSeenTool {
    fn spec(&self) -> ToolSpec {
        mark_seen_tool_spec()
    }

    async fn execute(&self, args: Value) -> Result<String, PluginError> {
        let parsed: MarkSeenArgs = serde_json::from_value(args)
            .map_err(|err| PluginError::InvalidInput(format!("invalid mark_seen args: {err}")))?;
        let now = Utc::now();
        let mut newly_marked = 0_usize;
        for entry in parsed.items {
            if self
                .seen_store
                .mark_seen(&entry.namespace, &entry.item_key, now)
                .await?
            {
                newly_marked += 1;
            }
        }
        Ok(json!({ "newly_marked": newly_marked }).to_string())
    }
}

fn fetch_digest_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "briefing.fetch_digest".into(),
        description: "Fetch configured RSS/Atom/HN/GitHub feeds, exclude previously seen items, and rank against memory/interests.md".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "source": { "type": "string", "description": "Optional feed name filter" }
            }
        }),
        risk_tier: RiskTier::Tier0ReadOnly,
        supports_dry_run: true,
        required_node: None,
    }
}

fn mark_seen_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "briefing.mark_seen".into(),
        description: "Record delivered briefing item keys in SQLite seen_items for deduplication"
            .into(),
        input_schema: json!({
            "type": "object",
            "required": ["items"],
            "properties": {
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["namespace", "item_key"],
                        "properties": {
                            "namespace": { "type": "string" },
                            "item_key": { "type": "string" }
                        }
                    }
                }
            }
        }),
        risk_tier: RiskTier::Tier1IsolatedWrite,
        supports_dry_run: false,
        required_node: None,
    }
}

fn render_digest_markdown(items: &[RankedFeedItem]) -> String {
    if items.is_empty() {
        return "No new matching briefing items.".into();
    }
    let mut lines = Vec::with_capacity(items.len() + 1);
    lines.push(format!("Personalized Briefing ({} items):", items.len()));
    for (idx, entry) in items.iter().enumerate() {
        let tags = if entry.matched_interests.is_empty() {
            String::new()
        } else {
            format!(" [{}]", entry.matched_interests.join(", "))
        };
        lines.push(format!(
            "{}. [{}] {}{} — {}",
            idx + 1,
            entry.item.source,
            entry.item.title,
            tags,
            entry.item.url
        ));
    }
    lines.join("\n")
}

fn default_schedules() -> Vec<String> {
    vec!["0 8 * * *".into(), "0 20 * * *".into()]
}

fn default_max_items() -> usize {
    15
}

fn default_timeout_secs() -> u64 {
    20
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::sync::Mutex;
    use uuid::Uuid;

    #[derive(Default)]
    struct StubSeenStore {
        seen: Mutex<BTreeSet<(String, String)>>,
    }

    #[async_trait]
    impl SeenItemStore for StubSeenStore {
        async fn is_seen(&self, namespace: &str, item_key: &str) -> Result<bool, PluginError> {
            let guard = self.seen.lock().expect("lock");
            Ok(guard.contains(&(namespace.to_owned(), item_key.to_owned())))
        }

        async fn mark_seen(
            &self,
            namespace: &str,
            item_key: &str,
            _now: DateTime<Utc>,
        ) -> Result<bool, PluginError> {
            let mut guard = self.seen.lock().expect("lock");
            Ok(guard.insert((namespace.to_owned(), item_key.to_owned())))
        }
    }

    struct StubFetcher {
        responses: BTreeMap<String, String>,
    }

    #[async_trait]
    impl FeedFetcher for StubFetcher {
        async fn fetch(&self, feed: &FeedSourceConfig) -> Result<String, PluginError> {
            self.responses
                .get(&feed.name)
                .cloned()
                .ok_or_else(|| PluginError::Transport(format!("missing stub feed `{}`", feed.name)))
        }
    }

    #[tokio::test]
    async fn parses_rss_atom_and_hn_filters_by_interests_and_deduplicates() {
        let dir = std::env::temp_dir().join(format!("paw-briefing-test-{}", Uuid::new_v4()));
        let mem_dir = dir.join("memory");
        fs::create_dir_all(&mem_dir).expect("mkdir");
        fs::write(
            mem_dir.join("interests.md"),
            "# Interests\n## High Priority\n- rust, wayland\n## Topics\n- sqlite\n## Mute\n- crypto\n",
        )
        .expect("write interests");

        let mut responses = BTreeMap::new();
        responses.insert(
            "tech_rss".into(),
            r"<rss><channel>
                <item>
                    <title><![CDATA[Rust &amp; Wayland compositor news]]></title>
                    <link>https://example.com/rust-wayland</link>
                    <guid>rss-1</guid>
                    <description>Fast &lt;b&gt;Wayland&lt;/b&gt; updates</description>
                </item>
                <item>
                    <title>Crypto token pump</title>
                    <link>https://example.com/crypto</link>
                    <guid>rss-2</guid>
                    <description>Should be muted</description>
                </item>
            </channel></rss>"
                .into(),
        );
        responses.insert(
            "gh_releases".into(),
            r#"<feed xmlns="http://www.w3.org/2005/Atom">
                <entry>
                    <id>tag:github.com,2026:Repository/1/v0.5.0</id>
                    <title>SQLite FTS5 v0.5.0</title>
                    <link rel="alternate" href="https://github.com/org/repo/releases/tag/v0.5.0"/>
                    <summary>Improved sqlite indexing</summary>
                </entry>
            </feed>"#
                .into(),
        );
        responses.insert(
            "hn_top".into(),
            r#"{"hits":[
                {"objectID":"101","title":"Unrelated gardening post","url":"https://example.com/garden"},
                {"objectID":"102","title":"Rust 2024 ergonomics","url":"https://example.com/rust24"}
            ]}"#
                .into(),
        );

        let cfg = BriefingConfig {
            feeds: vec![
                FeedSourceConfig {
                    name: "tech_rss".into(),
                    kind: FeedKind::Rss,
                    url: "https://example.com/rss.xml".into(),
                    namespace: None,
                },
                FeedSourceConfig {
                    name: "gh_releases".into(),
                    kind: FeedKind::GithubReleases,
                    url: "org/repo".into(),
                    namespace: None,
                },
                FeedSourceConfig {
                    name: "hn_top".into(),
                    kind: FeedKind::HackerNews,
                    url: "https://hn.algolia.com/api/v1/search".into(),
                    namespace: None,
                },
            ],
            ..BriefingConfig::default()
        };

        let seen = Arc::new(StubSeenStore::default());
        let plugin = BriefingPlugin::with_fetcher(
            cfg,
            dir.clone(),
            Arc::new(StubFetcher { responses }),
            seen,
        );

        assert_eq!(plugin.cron_specs().len(), 2);
        assert_eq!(plugin.tools().len(), 2);
        assert_eq!(plugin.tools()[0].spec().risk_tier, RiskTier::Tier0ReadOnly);
        assert_eq!(
            plugin.tools()[1].spec().risk_tier,
            RiskTier::Tier1IsolatedWrite
        );

        let now = DateTime::parse_from_rfc3339("2026-12-24T12:00:00Z")
            .expect("fixed dt")
            .with_timezone(&Utc);
        let first = plugin.run_briefing(now).await.expect("first briefing");
        assert_eq!(first.fetched_total, 5);
        assert_eq!(first.skipped_seen, 0);
        // Crypto item muted, gardening item unmatched; 3 matching items remain with highest priority first.
        assert_eq!(first.items.len(), 3);
        assert_eq!(first.items[0].item.title, "Rust & Wayland compositor news");
        assert_eq!(first.items[0].score, 6);
        assert_eq!(first.items[1].item.title, "Rust 2024 ergonomics");
        assert_eq!(first.items[2].item.title, "SQLite FTS5 v0.5.0");

        // Second run must deduplicate all previously delivered items.
        let second = plugin.run_briefing(now).await.expect("second briefing");
        assert_eq!(second.items.len(), 0);
        assert_eq!(second.skipped_seen, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn briefing_tools_handle_partial_feed_errors_and_malformed_mark_seen_args() {
        let dir = std::env::temp_dir().join(format!("paw-briefing-tools-{}", Uuid::new_v4()));
        let mut responses = BTreeMap::new();
        responses.insert(
            "good".into(),
            r"<rss><channel><item><title>Rust kernel update</title><link>https://example.com/1</link><guid>k1</guid></item></channel></rss>".into(),
        );
        let cfg = BriefingConfig {
            feeds: vec![
                FeedSourceConfig {
                    name: "good".into(),
                    kind: FeedKind::Rss,
                    url: "https://example.com/good.xml".into(),
                    namespace: None,
                },
                FeedSourceConfig {
                    name: "broken".into(),
                    kind: FeedKind::Rss,
                    url: "https://example.com/broken.xml".into(),
                    namespace: None,
                },
            ],
            ..BriefingConfig::default()
        };

        let seen = Arc::new(StubSeenStore::default());
        let plugin = BriefingPlugin::with_fetcher(
            cfg,
            dir.clone(),
            Arc::new(StubFetcher { responses }),
            seen,
        );
        let tools = plugin.tools();
        let fetch_tool = &tools[0];
        let mark_tool = &tools[1];

        let raw_digest = fetch_tool.execute(json!({})).await.expect("fetch_digest");
        let parsed: BriefingDigest = serde_json::from_str(&raw_digest).expect("parse digest");
        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.feed_errors.len(), 1);

        let bad_mark = mark_tool.execute(json!({"wrong": 1})).await.unwrap_err();
        assert!(matches!(bad_mark, PluginError::InvalidInput(_)));

        let marked = mark_tool
            .execute(json!({"items": [{"namespace": "briefing:good", "item_key": "k1"}]}))
            .await
            .expect("mark_seen");
        assert!(marked.contains("\"newly_marked\":1"));

        let after_mark = fetch_tool.execute(json!({})).await.expect("second fetch");
        let parsed_after: BriefingDigest =
            serde_json::from_str(&after_mark).expect("parse second digest");
        assert_eq!(parsed_after.items.len(), 0);
        assert_eq!(parsed_after.skipped_seen, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
