use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::StoreError;
use crate::projections::{read_existing_if_present, sanitize_project_slug};

/// File in the memory folder that lists the projects of each workspace.
pub const WORKSPACES_FILE: &str = "workspaces.toml";

/// Which projects may share notes, such as a company's own projects or one client's.
///
/// A project that is not listed is in a workspace of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspaces {
    names: BTreeSet<String>,
    by_project: BTreeMap<String, String>,
}

impl Workspaces {
    /// Read `workspaces.toml` from the memory folder. A missing file means nothing is listed.
    pub fn load(memory_dir: &Path) -> Result<Self, StoreError> {
        read_existing_if_present(&memory_dir.join(WORKSPACES_FILE))?
            .map_or_else(|| Ok(Self::default()), |raw| Self::parse(&raw))
    }

    /// Parse lines such as `company = ["shop", "video"]`.
    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        let listed: BTreeMap<String, Vec<String>> =
            toml::from_str(raw).map_err(|err| StoreError::InvalidWorkspaces(err.to_string()))?;
        let mut workspaces = Self::default();
        for (name, projects) in listed {
            for project in projects {
                let slug = sanitize_project_slug(&project).ok_or_else(|| {
                    StoreError::InvalidWorkspaces(format!("`{project}` is not a project name"))
                })?;
                if let Some(other) = workspaces.by_project.insert(slug, name.clone()) {
                    return Err(StoreError::InvalidWorkspaces(format!(
                        "project `{project}` is listed twice, in `{other}` and `{name}`"
                    )));
                }
            }
            workspaces.names.insert(name);
        }
        Ok(workspaces)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub(crate) fn includes(&self, workspace: &Workspace, project: &str) -> bool {
        self.of(project) == *workspace
    }

    pub(crate) fn of(&self, project: &str) -> Workspace {
        self.by_project.get(project).map_or_else(
            || Workspace::SingleProject(project.to_owned()),
            |name| Workspace::Named(name.clone()),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Workspace {
    Named(String),
    SingleProject(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_projects_share_a_workspace_and_unlisted_ones_stand_alone() {
        let workspaces =
            Workspaces::parse("company = [\"Shop\", \"video\"]\nclient = [\"bank\"]\nnew = []\n")
                .expect("parse");
        assert_eq!(workspaces.of("shop"), workspaces.of("video"));
        assert_ne!(workspaces.of("shop"), workspaces.of("bank"));
        assert_ne!(workspaces.of("other"), workspaces.of("another"));
        assert_ne!(workspaces.of("company"), workspaces.of("shop"));
        assert!(workspaces.contains("new") && !workspaces.contains("shop"));
    }

    #[test]
    fn mistakes_are_refused_instead_of_guessed() {
        for raw in [
            "company = [\"shop\"]\nclient = [\"shop\"]",
            "company = [\"shop\", \"Shop\"]",
            "company = [\"...\"]",
            "company = \"shop\"",
            "company = [",
        ] {
            assert!(
                matches!(
                    Workspaces::parse(raw),
                    Err(StoreError::InvalidWorkspaces(_))
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_missing_file_lists_nothing() {
        let missing = std::env::temp_dir().join(format!("paw-none-{}", uuid::Uuid::new_v4()));
        assert_eq!(
            Workspaces::load(&missing).expect("load"),
            Workspaces::default()
        );
    }
}
