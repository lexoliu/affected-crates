//! The rules file's own sections beside the determinator's, and the scope
//! each lane of a caller's CI gets from a selection.
//!
//! ```toml
//! [scope]
//! # An affected set reaching this share of a lane's packages is reported
//! # as workspace-wide.
//! workspace-wide-share = 0.7
//!
//! [[group]]
//! name = "portable"
//! # Package-name globs the lane builds, minus `exclude`.
//! packages = ["*"]
//! exclude = ["app-gpu"]
//! # Packages that count only when a changed file belongs to them, not when
//! # they are affected through a dependency.
//! direct = ["app"]
//! # Changed paths that hit the group whatever packages they affect.
//! paths = [".github/workflows/portable.yml"]
//! ```

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use determinator::rules::DeterminatorRules;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

/// The parsed rules file.
pub struct Rules {
    pub determinator: DeterminatorRules,
    pub workspace_wide_share: Option<f64>,
    groups: Vec<GroupSpec>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct ScopeSpec {
    workspace_wide_share: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct GroupSpec {
    name: String,
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    direct: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
}

impl Rules {
    /// Splits `[scope]` and `[[group]]` off the file and hands the rest to
    /// the determinator, which rejects keys it does not know.
    pub fn parse(text: &str) -> Result<Self> {
        let mut table: Table = text.parse()?;
        let scope: ScopeSpec = table
            .remove("scope")
            .map(Value::try_into)
            .transpose()
            .context("[scope] did not parse")?
            .unwrap_or_default();
        let groups: Vec<GroupSpec> = table
            .remove("group")
            .map(Value::try_into)
            .transpose()
            .context("[[group]] did not parse")?
            .unwrap_or_default();
        let determinator = Value::Table(table)
            .try_into()
            .context("determinator rules did not parse")?;
        if let Some(share) = scope.workspace_wide_share {
            ensure!(
                share > 0.0 && share <= 1.0,
                "workspace-wide-share must be in (0, 1], got {share}"
            );
        }
        let mut names = BTreeSet::new();
        for group in &groups {
            ensure!(!group.name.is_empty(), "a [[group]] has an empty name");
            ensure!(
                names.insert(group.name.as_str()),
                "group `{}` is declared twice",
                group.name
            );
        }
        Ok(Self {
            determinator,
            workspace_wide_share: scope.workspace_wide_share,
            groups,
        })
    }

    /// Resolves every group's package globs against the workspace members.
    /// A glob naming no member fails, so a group cannot drift silently from
    /// the package graph.
    pub fn groups(&self, members: &[String]) -> Result<Vec<Group>> {
        self.groups
            .iter()
            .map(|spec| {
                let name = &spec.name;
                let select = |key: &str, patterns: &[String]| -> Result<BTreeSet<String>> {
                    let mut selected = BTreeSet::new();
                    for pattern in patterns {
                        let matcher = Glob::new(pattern)
                            .with_context(|| format!("group `{name}`: {key} glob `{pattern}`"))?
                            .compile_matcher();
                        let before = selected.len();
                        selected.extend(members.iter().filter(|m| matcher.is_match(m)).cloned());
                        if selected.len() == before && !members.iter().any(|m| matcher.is_match(m))
                        {
                            bail!(
                                "group `{name}`: {key} glob `{pattern}` names no workspace member"
                            );
                        }
                    }
                    Ok(selected)
                };
                let mut lane = select("packages", &spec.packages)?;
                for excluded in select("exclude", &spec.exclude)? {
                    lane.remove(&excluded);
                }
                let direct = select("direct", &spec.direct)?;
                let mut paths = GlobSetBuilder::new();
                for pattern in &spec.paths {
                    paths.add(
                        GlobBuilder::new(pattern)
                            .literal_separator(true)
                            .build()
                            .with_context(|| format!("group `{name}`: path glob `{pattern}`"))?,
                    );
                }
                Ok(Group {
                    name: name.clone(),
                    lane,
                    direct,
                    paths: paths
                        .build()
                        .with_context(|| format!("group `{name}`: path globs"))?,
                })
            })
            .collect()
    }
}

/// One named lane of the caller's CI.
pub struct Group {
    name: String,
    /// The packages the lane builds.
    lane: BTreeSet<String>,
    /// Packages counted only when a changed file belongs to them.
    direct: BTreeSet<String>,
    paths: GlobSet,
}

/// What the diff selected, before it is split into lanes.
pub enum Selection<'a> {
    /// No diff: everything is in scope.
    Everything,
    /// A changed path can reach any package.
    Workspace { paths: &'a [String] },
    /// The affected packages.
    Packages {
        affected: &'a BTreeSet<String>,
        changed: &'a BTreeSet<String>,
        paths: &'a [String],
    },
}

/// A lane's scope, as cargo and nextest arguments.
#[derive(Serialize)]
pub struct Scope {
    /// `workspace`, the space-separated in-scope names, or empty.
    pub packages: String,
    /// `packages` as cargo `-p` flags; empty when `packages` is `workspace`.
    pub package_args: String,
    /// `packages` as a nextest filterset: `all()` for the workspace,
    /// `none()` for an empty set, so a caller can always pass it to `-E`
    /// without confusing empty with all. It narrows which tests run
    /// without changing which packages are built, so feature unification
    /// and build caches stay as they are.
    pub nextest_filterset: String,
    /// The lane builds the whole workspace, or the in-scope share of its
    /// packages reaches `workspace-wide-share`.
    pub workspace_wide: bool,
}

impl Scope {
    /// The whole workspace.
    pub fn workspace() -> Self {
        Self {
            packages: "workspace".to_string(),
            package_args: String::new(),
            nextest_filterset: "all()".to_string(),
            workspace_wide: true,
        }
    }

    /// The scope of `names` within a lane of `lane_size` packages.
    pub fn listed<'n>(
        names: impl IntoIterator<Item = &'n String>,
        lane_size: usize,
        share: Option<f64>,
    ) -> Self {
        let names: Vec<&String> = names.into_iter().collect();
        let join = |render: fn(&str) -> String, separator: &str| {
            names
                .iter()
                .map(|name| render(name))
                .collect::<Vec<_>>()
                .join(separator)
        };
        #[expect(
            clippy::cast_precision_loss,
            reason = "package counts are far below f64's exact integer range"
        )]
        let workspace_wide = !names.is_empty()
            && (names.len() == lane_size
                || share.is_some_and(|share| names.len() as f64 >= share * lane_size as f64));
        Self {
            packages: join(str::to_string, " "),
            package_args: join(|name| format!("-p {name}"), " "),
            nextest_filterset: if names.is_empty() {
                "none()".to_string()
            } else {
                join(|name| format!("package(={name})"), " | ")
            },
            workspace_wide,
        }
    }
}

/// A group's verdict.
#[derive(Serialize)]
pub struct GroupReport {
    /// The lane has work: a package it builds is in scope, or a changed path
    /// matches its `paths`.
    pub hit: bool,
    #[serde(flatten)]
    pub scope: Scope,
}

impl Group {
    /// The scope when everything in the lane is in scope: the
    /// whole-workspace rendering when the lane is every member, the full
    /// lane listed otherwise.
    fn full_scope(&self, member_count: usize, share: Option<f64>) -> Scope {
        if self.lane.is_empty() {
            Scope::listed([], 0, share)
        } else if self.lane.len() == member_count {
            Scope::workspace()
        } else {
            Scope::listed(&self.lane, self.lane.len(), share)
        }
    }

    pub fn evaluate(
        &self,
        selection: &Selection<'_>,
        member_count: usize,
        share: Option<f64>,
    ) -> (String, GroupReport) {
        let path_hit = |paths: &[String]| paths.iter().any(|path| self.paths.is_match(path));
        let report = match selection {
            Selection::Everything => GroupReport {
                hit: true,
                scope: self.full_scope(member_count, share),
            },
            Selection::Workspace { paths } => GroupReport {
                hit: !self.lane.is_empty() || path_hit(paths),
                scope: self.full_scope(member_count, share),
            },
            Selection::Packages {
                affected,
                changed,
                paths,
            } => {
                let in_lane: Vec<&String> = affected
                    .iter()
                    .filter(|name| {
                        self.lane.contains(*name)
                            && (!self.direct.contains(*name) || changed.contains(*name))
                    })
                    .collect();
                GroupReport {
                    hit: !in_lane.is_empty() || path_hit(paths),
                    scope: Scope::listed(in_lane, self.lane.len(), share),
                }
            }
        };
        (self.name.clone(), report)
    }
}

/// Every group's verdict, by name.
pub fn evaluate(
    groups: &[Group],
    selection: &Selection<'_>,
    members: &[String],
    share: Option<f64>,
) -> BTreeMap<String, GroupReport> {
    groups
        .iter()
        .map(|group| group.evaluate(selection, members.len(), share))
        .collect()
}
