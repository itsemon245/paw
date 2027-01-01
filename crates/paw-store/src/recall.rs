use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use paw_core::MemoryFact;

use crate::workspaces::Workspace;
use crate::{Store, StoreError, Workspaces};

const KEY_WEIGHT: f64 = 1.5;
/// Matches scoring below this share of the best match are usually one shared common word.
const MIN_SHARE_OF_BEST: f64 = 0.35;
/// A single shared word counts only if it names the fact or is this much of the whole question.
const MIN_SINGLE_WORD_COVERAGE: f64 = 0.3;

const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "am", "an", "and", "any", "are", "as", "at",
    "be", "because", "been", "before", "but", "by", "can", "could", "did", "do", "does", "doing",
    "for", "from", "get", "go", "had", "has", "have", "he", "her", "here", "him", "his", "how",
    "i", "if", "in", "into", "is", "it", "its", "just", "let", "like", "me", "more", "my", "need",
    "no", "not", "now", "of", "ok", "on", "one", "or", "our", "out", "please", "project", "s",
    "she", "should", "so", "some", "t", "than", "that", "the", "their", "them", "then", "there",
    "these", "they", "this", "those", "to", "up", "us", "want", "was", "we", "were", "what",
    "when", "where", "which", "who", "why", "will", "with", "would", "yes", "you", "your",
];

/// Who the recalled facts are for, which decides what may be included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallAudience {
    /// A job started by the owner: profile, people and project facts.
    Owner,
    /// A job influenced by outside text: project facts only, never personal ones.
    External,
}

impl RecallAudience {
    fn allows(self, scope: &str) -> bool {
        scope.starts_with("project:")
            || (self == Self::Owner && matches!(scope, "profile" | "people"))
    }
}

/// What to recall facts for.
#[derive(Debug, Clone, Copy)]
pub struct RecallRequest<'a> {
    pub prompt: &'a str,
    pub audience: RecallAudience,
    /// Workspace chosen for the job. Without one, the projects the owner names decide.
    pub workspace: Option<&'a str>,
    pub workspaces: &'a Workspaces,
    pub limit: usize,
}

impl RecallRequest<'_> {
    /// The only workspace whose project facts may be used, or `None` when it is not certain.
    ///
    /// Outside text never decides this, because a message could name any project.
    fn active_workspace(&self, named_projects: &BTreeSet<String>) -> Option<Workspace> {
        if let Some(name) = self.workspace {
            return self
                .workspaces
                .contains(name)
                .then(|| Workspace::Named(name.to_owned()));
        }
        if self.audience == RecallAudience::External {
            return None;
        }
        let mut named: BTreeSet<Workspace> = named_projects
            .iter()
            .map(|project| self.workspaces.of(project))
            .collect();
        let first = named.pop_first()?;
        named.is_empty().then_some(first)
    }
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Every place where the words spell `slug`, so "photo-shop", "Photo Shop" and "photoshop" match.
fn project_mentions(words: &[String], slug: &str) -> Vec<Range<usize>> {
    let target = self::words(slug).concat();
    (0..words.len())
        .filter_map(|start| {
            let mut joined = String::new();
            for (offset, word) in words[start..].iter().enumerate() {
                joined.push_str(word);
                if joined == target {
                    return Some(start..start + offset + 1);
                }
                if !target.starts_with(&joined) {
                    break;
                }
            }
            None
        })
        .collect()
}

/// The projects named in `words` and the positions of their names.
///
/// The longest name wins where names overlap, and everyday words such as "to do" never count.
fn find_named_projects(
    words: &[String],
    slugs: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<usize>) {
    let mut mentions: Vec<(Range<usize>, &str)> = slugs
        .iter()
        .flat_map(|slug| {
            project_mentions(words, slug)
                .into_iter()
                .map(move |span| (span, slug.as_str()))
        })
        .filter(|(span, _)| {
            !words[span.clone()]
                .iter()
                .all(|word| STOPWORDS.contains(&word.as_str()))
        })
        .collect();
    mentions.sort_by_key(|(span, _)| (Reverse(span.len()), span.start));

    let mut names = BTreeSet::new();
    let mut taken: Vec<Range<usize>> = Vec::new();
    for (span, slug) in mentions {
        let overlaps = |other: &Range<usize>| span.start < other.end && other.start < span.end;
        if taken.iter().any(|other| *other != span && overlaps(other)) {
            continue;
        }
        names.insert(slug.to_owned());
        taken.push(span);
    }
    (names, taken.into_iter().flatten().collect())
}

/// Reduce a word to a rough root so "deploys", "deployed" and "deployment" compare equal.
fn root(word: &str) -> String {
    let mut stem = word;
    if let Some(base) = stem.strip_suffix("ies").filter(|b| b.len() >= 3) {
        return format!("{base}y");
    }
    if !stem.ends_with("ss") && !stem.ends_with("us") {
        stem = stem
            .strip_suffix('s')
            .filter(|b| b.len() >= 3)
            .unwrap_or(stem);
    }
    for suffix in ["ment", "ing", "ure", "ed"] {
        if let Some(base) = stem
            .strip_suffix(suffix)
            .filter(|b| b.len() >= 3 && b.contains(['a', 'e', 'i', 'o', 'u', 'y']))
        {
            stem = base;
            break;
        }
    }
    let mut letters = stem.chars().rev();
    if let (Some(last), Some(previous)) = (letters.next(), letters.next())
        && last == previous
        && stem.len() < word.len()
        && stem.len() > 3
        && !matches!(last, 's' | 'l')
    {
        stem = &stem[..stem.len() - last.len_utf8()];
    }
    stem.strip_suffix('e')
        .filter(|b| b.len() >= 3)
        .unwrap_or(stem)
        .to_owned()
}

struct Candidate {
    fact: MemoryFact,
    key_roots: BTreeSet<String>,
    all_roots: BTreeSet<String>,
}

impl Candidate {
    fn new(fact: MemoryFact) -> Self {
        let key_roots: BTreeSet<String> = words(&fact.key).iter().map(|w| root(w)).collect();
        let mut all_roots: BTreeSet<String> =
            words(&fact.content).iter().map(|w| root(w)).collect();
        all_roots.extend(key_roots.iter().cloned());
        Self {
            fact,
            key_roots,
            all_roots,
        }
    }

    /// Score by how rare the shared words are, or `None` when the overlap is too weak to matter.
    fn score(&self, rarity: &BTreeMap<String, f64>) -> Option<f64> {
        let mut matched = 0_usize;
        let mut names_fact = false;
        let mut covered = 0.0;
        let mut score = 0.0;
        for (term, weight) in rarity {
            if !self.all_roots.contains(term) {
                continue;
            }
            matched += 1;
            covered += weight;
            let in_key = self.key_roots.contains(term);
            names_fact |= in_key;
            score += if in_key { weight * KEY_WEIGHT } else { *weight };
        }
        let asked: f64 = rarity.values().sum();
        let strong_enough = matched >= 2
            || names_fact
            || (matched == 1 && covered >= asked * MIN_SINGLE_WORD_COVERAGE);
        strong_enough.then_some(score)
    }
}

fn as_weight(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

impl Store {
    /// Find the few current facts relevant to a prompt, best first.
    ///
    /// Project facts come from one workspace only. Naming a project also limits them to that
    /// project and to facts that mention it. Returns nothing rather than weak matches, and never
    /// returns episodic records, interests or replaced values.
    pub fn recall(&self, request: &RecallRequest<'_>) -> Result<Vec<MemoryFact>, StoreError> {
        let facts = self.list_memory_facts(None)?;
        let projects: BTreeSet<String> = facts
            .iter()
            .filter_map(|fact| fact.scope.strip_prefix("project:").map(str::to_owned))
            .collect();
        let prompt_words = words(request.prompt);
        let (named_projects, name_positions) = find_named_projects(&prompt_words, &projects);
        let active = request.active_workspace(&named_projects);
        let candidates: Vec<Candidate> = facts
            .into_iter()
            .filter(|fact| request.audience.allows(&fact.scope))
            .filter(|fact| match fact.scope.strip_prefix("project:") {
                Some(project) => active
                    .as_ref()
                    .is_some_and(|workspace| request.workspaces.includes(workspace, project)),
                None => true,
            })
            .map(Candidate::new)
            .collect();

        let terms: BTreeSet<String> = prompt_words
            .iter()
            .enumerate()
            .filter(|(position, word)| {
                !name_positions.contains(position) && !STOPWORDS.contains(&word.as_str())
            })
            .map(|(_, word)| root(word))
            .collect();
        let rarity: BTreeMap<String, f64> = terms
            .into_iter()
            .map(|term| {
                let containing = candidates
                    .iter()
                    .filter(|c| c.all_roots.contains(&term))
                    .count();
                let weight =
                    (1.0 + as_weight(candidates.len()) / as_weight(containing.max(1))).ln();
                (term, weight)
            })
            .collect();

        let mut scored: Vec<(f64, MemoryFact)> = candidates
            .into_iter()
            .filter(|c| concerns_named_project(&c.fact, &named_projects, &projects))
            .filter_map(|c| c.score(&rarity).map(|score| (score, c.fact)))
            .collect();
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| (&a.1.scope, &a.1.key).cmp(&(&b.1.scope, &b.1.key)))
        });
        let cutoff = scored
            .first()
            .map_or(0.0, |(best, _)| best * MIN_SHARE_OF_BEST);
        Ok(scored
            .into_iter()
            .take(request.limit)
            .take_while(|(score, _)| *score >= cutoff)
            .map(|(_, fact)| fact)
            .collect())
    }
}

fn concerns_named_project(
    fact: &MemoryFact,
    named_projects: &BTreeSet<String>,
    all_projects: &BTreeSet<String>,
) -> bool {
    let Some(slug) = fact.scope.strip_prefix("project:") else {
        return true;
    };
    if named_projects.is_empty() || named_projects.contains(slug) {
        return true;
    }
    let text = words(&format!("{} {}", fact.key, fact.content));
    let (mentioned, _) = find_named_projects(&text, all_projects);
    !mentioned.is_disjoint(named_projects)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_word_forms_share_a_root_and_unrelated_words_do_not() {
        for group in [
            &["deploy", "deploys", "deployed", "deploying", "deployment"][..],
            &["fail", "failed", "failing", "failure", "failures"],
            &["query", "queries"],
            &["cache", "caches", "cached", "caching"],
            &["run", "running", "runs"],
            &["access", "accessed"],
        ] {
            let roots: BTreeSet<String> = group.iter().map(|w| root(w)).collect();
            assert_eq!(roots.len(), 1, "{group:?} gave {roots:?}");
        }
        assert_ne!(root("status"), root("state"));
        assert_ne!(root("string"), root("str"));
        assert_eq!(root("naïve"), "naïv");
    }
}
