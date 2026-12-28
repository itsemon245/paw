use std::time::Duration;

use async_trait::async_trait;
use paw_core::PluginError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Supported briefing feed source formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedKind {
    Rss,
    Atom,
    HackerNews,
    GithubReleases,
}

/// Declarative feed source entry from `[plugins.settings.briefing]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedSourceConfig {
    pub name: String,
    pub kind: FeedKind,
    pub url: String,
    #[serde(default)]
    pub namespace: Option<String>,
}

impl FeedSourceConfig {
    pub fn effective_namespace(&self) -> String {
        self.namespace
            .clone()
            .unwrap_or_else(|| format!("briefing:{}", self.name))
    }

    /// Resolve shorthand `owner/repo` into the public GitHub releases Atom feed URL.
    pub fn resolved_url(&self) -> String {
        if self.kind == FeedKind::GithubReleases
            && !self.url.starts_with("http://")
            && !self.url.starts_with("https://")
        {
            return format!(
                "https://github.com/{}/releases.atom",
                self.url.trim_matches('/')
            );
        }
        self.url.clone()
    }
}

/// Normalized item extracted from RSS, Atom, GitHub Releases, or Hacker News feeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedItem {
    pub item_key: String,
    pub source: String,
    pub namespace: String,
    pub title: String,
    pub url: String,
    pub summary: String,
    pub published_at: Option<String>,
}

/// Pluggable transport for fetching raw feed payloads (stubbed in deterministic tests).
#[async_trait]
pub trait FeedFetcher: Send + Sync {
    async fn fetch(&self, feed: &FeedSourceConfig) -> Result<String, PluginError>;
}

/// Production HTTP feed fetcher backed by `reqwest`.
pub struct HttpFeedFetcher {
    client: reqwest::Client,
}

impl HttpFeedFetcher {
    pub fn new(timeout: Duration) -> Result<Self, PluginError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(concat!("paw-briefing/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| PluginError::Transport(format!("failed building HTTP client: {err}")))?;
        Ok(Self { client })
    }
}

const MAX_FEED_BODY_BYTES: usize = 4 * 1024 * 1024;

#[async_trait]
impl FeedFetcher for HttpFeedFetcher {
    async fn fetch(&self, feed: &FeedSourceConfig) -> Result<String, PluginError> {
        let url = feed.resolved_url();
        let mut resp = self.client.get(&url).send().await.map_err(|err| {
            PluginError::Transport(format!("feed `{}` fetch failed: {err}", feed.name))
        })?;
        if !resp.status().is_success() {
            return Err(PluginError::Transport(format!(
                "feed `{}` returned HTTP {}",
                feed.name,
                resp.status()
            )));
        }
        if let Some(len) = resp.content_length()
            && len > MAX_FEED_BODY_BYTES as u64
        {
            return Err(PluginError::Transport(format!(
                "feed `{}` Content-Length ({len} bytes) exceeded {MAX_FEED_BODY_BYTES}-byte cap",
                feed.name
            )));
        }
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            PluginError::Transport(format!("feed `{}` body read failed: {err}", feed.name))
        })? {
            if raw.len().saturating_add(chunk.len()) > MAX_FEED_BODY_BYTES {
                return Err(PluginError::Transport(format!(
                    "feed `{}` body exceeded {MAX_FEED_BODY_BYTES}-byte cap",
                    feed.name
                )));
            }
            raw.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }
}

/// Parse raw XML or JSON feed text according to `feed.kind`.
pub fn parse_feed(feed: &FeedSourceConfig, raw: &str) -> Result<Vec<FeedItem>, PluginError> {
    match feed.kind {
        FeedKind::Rss => Ok(parse_rss_items(feed, raw)),
        FeedKind::Atom | FeedKind::GithubReleases => Ok(parse_atom_entries(feed, raw)),
        FeedKind::HackerNews => parse_hacker_news(feed, raw),
    }
}

fn parse_rss_items(feed: &FeedSourceConfig, xml: &str) -> Vec<FeedItem> {
    let namespace = feed.effective_namespace();
    extract_blocks(xml, "item")
        .into_iter()
        .filter_map(|block| {
            let title = extract_tag_text(&block, "title")?;
            let link = extract_tag_text(&block, "link").unwrap_or_default();
            let guid = extract_tag_text(&block, "guid").unwrap_or_else(|| link.clone());
            let summary = extract_tag_text(&block, "description")
                .or_else(|| extract_tag_text(&block, "content:encoded"))
                .unwrap_or_default();
            let published_at = extract_tag_text(&block, "pubDate");
            let item_key = if guid.is_empty() { title.clone() } else { guid };
            Some(FeedItem {
                item_key,
                source: feed.name.clone(),
                namespace: namespace.clone(),
                title: clean_text(&title),
                url: link.trim().to_owned(),
                summary: strip_html_tags(&clean_text(&summary)),
                published_at,
            })
        })
        .collect()
}

fn parse_atom_entries(feed: &FeedSourceConfig, xml: &str) -> Vec<FeedItem> {
    let namespace = feed.effective_namespace();
    extract_blocks(xml, "entry")
        .into_iter()
        .filter_map(|block| {
            let title = extract_tag_text(&block, "title")?;
            let link = extract_atom_link(&block)
                .or_else(|| extract_tag_text(&block, "link"))
                .unwrap_or_default();
            let id = extract_tag_text(&block, "id").unwrap_or_else(|| link.clone());
            let summary = extract_tag_text(&block, "summary")
                .or_else(|| extract_tag_text(&block, "content"))
                .unwrap_or_default();
            let published_at = extract_tag_text(&block, "updated")
                .or_else(|| extract_tag_text(&block, "published"));
            let item_key = if id.is_empty() { title.clone() } else { id };
            Some(FeedItem {
                item_key,
                source: feed.name.clone(),
                namespace: namespace.clone(),
                title: clean_text(&title),
                url: link.trim().to_owned(),
                summary: strip_html_tags(&clean_text(&summary)),
                published_at,
            })
        })
        .collect()
}

fn parse_hacker_news(feed: &FeedSourceConfig, raw: &str) -> Result<Vec<FeedItem>, PluginError> {
    let trimmed = raw.trim_start();
    if trimmed.starts_with('<') {
        return Ok(parse_rss_items(feed, raw));
    }

    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        PluginError::InvalidInput(format!("invalid HN JSON for `{}`: {err}", feed.name))
    })?;
    let rows = parsed
        .get("hits")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .ok_or_else(|| {
            PluginError::InvalidInput(format!(
                "HN payload for `{}` must be an array or object with `hits`",
                feed.name
            ))
        })?;

    let namespace = feed.effective_namespace();
    let mut items = Vec::new();
    for row in rows {
        let Some(title) = row.get("title").and_then(Value::as_str) else {
            continue;
        };
        let id = row
            .get("objectID")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| row.get("id").and_then(Value::as_u64).map(|n| n.to_string()))
            .unwrap_or_else(|| title.to_owned());
        let url = row
            .get("url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map_or_else(
                || format!("https://news.ycombinator.com/item?id={id}"),
                ToOwned::to_owned,
            );
        let summary = row
            .get("story_text")
            .or_else(|| row.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let published_at = row
            .get("created_at")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        items.push(FeedItem {
            item_key: format!("hn:{id}"),
            source: feed.name.clone(),
            namespace: namespace.clone(),
            title: clean_text(title),
            url,
            summary: strip_html_tags(&clean_text(&summary)),
            published_at,
        });
    }
    Ok(items)
}

fn extract_blocks(xml: &str, tag: &str) -> Vec<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;

    while let Some(start) = rest.find(&open_prefix) {
        let after_prefix = &rest[start + open_prefix.len()..];
        let next_char = after_prefix.chars().next();
        if !matches!(next_char, Some('>' | ' ' | '\n' | '\r' | '\t')) {
            rest = after_prefix;
            continue;
        }
        let Some(open_end) = after_prefix.find('>') else {
            break;
        };
        let body_start = &after_prefix[open_end + 1..];
        let Some(close_idx) = body_start.find(&close_tag) else {
            break;
        };
        out.push(body_start[..close_idx].to_owned());
        rest = &body_start[close_idx + close_tag.len()..];
    }
    out
}

fn extract_tag_text(block: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut rest = block;

    while let Some(start) = rest.find(&open_prefix) {
        let after_prefix = &rest[start + open_prefix.len()..];
        let next_char = after_prefix.chars().next();
        if !matches!(next_char, Some('>' | ' ' | '\n' | '\r' | '\t')) {
            rest = after_prefix;
            continue;
        }
        let open_end = after_prefix.find('>')?;
        if after_prefix[..open_end].trim_end().ends_with('/') {
            rest = &after_prefix[open_end + 1..];
            continue;
        }
        let body = &after_prefix[open_end + 1..];
        let close_idx = body.find(&close_tag)?;
        return Some(unescape_xml(strip_cdata(body[..close_idx].trim())));
    }
    None
}

fn extract_atom_link(block: &str) -> Option<String> {
    let mut rest = block;
    let mut fallback = None;
    while let Some(idx) = rest.find("<link") {
        let after = &rest[idx + 5..];
        let end = after.find('>')?;
        let attrs = &after[..end];
        if let Some(href) = extract_attr(attrs, "href") {
            let is_alternate =
                extract_attr(attrs, "rel").is_none_or(|rel| rel.eq_ignore_ascii_case("alternate"));
            if is_alternate {
                return Some(unescape_xml(&href));
            }
            if fallback.is_none() {
                fallback = Some(unescape_xml(&href));
            }
        }
        rest = &after[end + 1..];
    }
    fallback
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let pattern = format!("{name}=");
    let start = attrs.find(&pattern)? + pattern.len();
    let rest = attrs[start..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let after_quote = &rest[quote.len_utf8()..];
    let end = after_quote.find(quote)?;
    Some(after_quote[..end].to_owned())
}

fn strip_cdata(raw: &str) -> &str {
    raw.strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(raw)
}

fn unescape_xml(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

fn strip_html_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut inside_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => out.push(ch),
            _ => {}
        }
    }
    clean_text(&out)
}

fn clean_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
