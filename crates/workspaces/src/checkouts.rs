// Copyright 2026 JJy <jjyruby@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Unified Project checkout discovery and path resolution.
//!
//! Git (`git worktree list`) is the single source of truth for physical checkouts;
//! SQLite `Card` and `ManagedWorktree` records act purely as overlay metadata.

use crate::Ops;
use anyhow::{Result, ensure};
use canban_types::{Card, ManagedWorktree, Project, ProjectCheckout, ProjectCheckoutKind};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

fn non_empty_trimmed(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

impl Ops {
    fn canonical_or_raw(&self, path: &str) -> PathBuf {
        self.host
            .canonical(Path::new(path))
            .unwrap_or_else(|_| PathBuf::from(path))
    }

    fn build_project_checkout(
        project: &Project,
        path: String,
        git_branch: Option<&str>,
        is_project_root: bool,
        active_cards_at_path: Option<&Vec<&Card>>,
        managed_at_path: Option<&ManagedWorktree>,
    ) -> ProjectCheckout {
        let unique_card = active_cards_at_path
            .filter(|list| list.len() == 1)
            .map(|list| list[0]);
        let card_id = unique_card.map(|c| c.id.clone());
        let managed_worktree_id = managed_at_path.map(|w| w.id.clone());

        let kind = if is_project_root {
            ProjectCheckoutKind::Project
        } else if unique_card.is_some() {
            ProjectCheckoutKind::Card
        } else if managed_at_path.is_some() {
            ProjectCheckoutKind::ManagedWorktree
        } else {
            ProjectCheckoutKind::ExternalWorktree
        };

        let branch = non_empty_trimmed(git_branch)
            .or_else(|| {
                unique_card
                    .and_then(|c| c.checkout())
                    .and_then(|co| non_empty_trimmed(co.branch))
            })
            .or_else(|| managed_at_path.and_then(|w| non_empty_trimmed(Some(&w.branch))))
            .or_else(|| {
                is_project_root
                    .then(|| non_empty_trimmed(project.target_branch.as_deref()))
                    .flatten()
            });

        ProjectCheckout {
            kind,
            path,
            branch,
            card_id,
            managed_worktree_id,
        }
    }

    /// Lists all physical Git checkouts for `project`, using `git worktree list` as the
    /// primary source of truth and overlaying active `Card` and `ManagedWorktree` metadata.
    pub fn list_project_checkouts(
        &self,
        project: &Project,
        cards: &[Card],
        managed: &[ManagedWorktree],
    ) -> Vec<ProjectCheckout> {
        let proj_canon = self.canonical_or_raw(&project.directory);

        let mut active_cards_by_canon: BTreeMap<PathBuf, Vec<&Card>> = BTreeMap::new();
        for c in cards {
            if c.project_id == project.id
                && c.removed_at.is_none()
                && c.active()
                && let Some(co) = c.checkout()
            {
                active_cards_by_canon
                    .entry(self.canonical_or_raw(co.path))
                    .or_default()
                    .push(c);
            }
        }

        let mut managed_by_canon: BTreeMap<PathBuf, &ManagedWorktree> = BTreeMap::new();
        for wt in managed {
            if wt.project_id == project.id && !wt.path.trim().is_empty() {
                managed_by_canon
                    .entry(self.canonical_or_raw(&wt.path))
                    .or_insert(wt);
            }
        }

        let git_wts = self.list_git_worktrees(Path::new(&project.directory));
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();

        // 1. Always emit the main project checkout first, enriched with live Git branch if available.
        let proj_git_branch = git_wts
            .iter()
            .find(|wt| self.canonical_or_raw(&wt.path) == proj_canon)
            .and_then(|wt| wt.branch.as_deref());
        seen.insert(proj_canon.clone());
        out.push(Self::build_project_checkout(
            project,
            project.directory.clone(),
            proj_git_branch,
            true,
            active_cards_by_canon.get(&proj_canon),
            managed_by_canon.get(&proj_canon).copied(),
        ));

        // 2. Emit every live Git worktree discovered by `git worktree list`.
        for wt in &git_wts {
            let canon = self.canonical_or_raw(&wt.path);
            if !seen.insert(canon.clone()) {
                continue;
            }
            out.push(Self::build_project_checkout(
                project,
                wt.path.clone(),
                wt.branch.as_deref(),
                false,
                active_cards_by_canon.get(&canon),
                managed_by_canon.get(&canon).copied(),
            ));
        }

        // 3. Include existing on-disk Card / ManagedWorktree checkouts not reported by `git worktree list`
        // (e.g. uninitialized repos or synthetic fixtures).
        for (canon, list) in &active_cards_by_canon {
            if let Some(first) = list.first()
                && let Some(co) = first.checkout()
                && self.host.is_dir(Path::new(co.path))
                && seen.insert(canon.clone())
            {
                out.push(Self::build_project_checkout(
                    project,
                    co.path.to_owned(),
                    None,
                    false,
                    Some(list),
                    managed_by_canon.get(canon).copied(),
                ));
            }
        }
        for (canon, wt) in &managed_by_canon {
            if self.host.is_dir(Path::new(&wt.path)) && seen.insert(canon.clone()) {
                out.push(Self::build_project_checkout(
                    project,
                    wt.path.clone(),
                    None,
                    false,
                    active_cards_by_canon.get(canon),
                    Some(*wt),
                ));
            }
        }

        out
    }

    /// Lists physical Git checkouts for a standalone repository outside any registered Project.
    pub fn list_standalone_checkouts(
        &self,
        cwd: &str,
        fallback_branch: Option<&str>,
    ) -> Vec<ProjectCheckout> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for wt in self.list_git_worktrees(Path::new(cwd)) {
            let canon = self.canonical_or_raw(&wt.path);
            if seen.insert(canon) {
                out.push(ProjectCheckout {
                    kind: ProjectCheckoutKind::ExternalWorktree,
                    path: wt.path,
                    branch: non_empty_trimmed(wt.branch.as_deref()),
                    card_id: None,
                    managed_worktree_id: None,
                });
            }
        }
        if out.is_empty() {
            out.push(ProjectCheckout {
                kind: ProjectCheckoutKind::ExternalWorktree,
                path: cwd.to_owned(),
                branch: non_empty_trimmed(fallback_branch),
                card_id: None,
                managed_worktree_id: None,
            });
        }
        out
    }

    /// Resolves and validates an exact checkout root `req_path` belonging to `project`.
    /// Fast-paths Project / Card / ManagedWorktree overlays and lazily falls back to
    /// `git worktree list` for external worktrees created outside Canban.
    pub fn resolve_project_checkout(
        &self,
        project: &Project,
        cards: &[Card],
        managed: &[ManagedWorktree],
        req_path: &str,
    ) -> Result<Option<ProjectCheckout>> {
        let req = req_path.trim();
        ensure!(!req.is_empty(), "Checkout path cannot be empty");
        ensure!(
            !Path::new(req)
                .components()
                .any(|comp| matches!(comp, Component::ParentDir)),
            "Checkout path cannot contain '..'"
        );

        let proj_cards: Vec<&Card> = cards
            .iter()
            .filter(|c| c.project_id == project.id && c.removed_at.is_none())
            .collect();
        let proj_managed: Vec<&ManagedWorktree> = managed
            .iter()
            .filter(|w| w.project_id == project.id && !w.path.trim().is_empty())
            .collect();

        let active_matches = |target: &str| -> Vec<&Card> {
            proj_cards
                .iter()
                .copied()
                .filter(|c| {
                    c.active()
                        && c.checkout()
                            .is_some_and(|co| self.paths_match(target, co.path))
                })
                .collect()
        };

        if self.paths_match(req, &project.directory) {
            let active = active_matches(&project.directory);
            let managed_hit = proj_managed
                .iter()
                .copied()
                .find(|w| self.paths_match(&project.directory, &w.path));
            return Ok(Some(Self::build_project_checkout(
                project,
                project.directory.clone(),
                None,
                true,
                (!active.is_empty()).then_some(&active),
                managed_hit,
            )));
        }

        if let Some(matched_wt) = proj_managed
            .iter()
            .copied()
            .find(|w| self.paths_match(req, &w.path))
        {
            let active = active_matches(&matched_wt.path);
            return Ok(Some(Self::build_project_checkout(
                project,
                matched_wt.path.clone(),
                None,
                false,
                (!active.is_empty()).then_some(&active),
                Some(matched_wt),
            )));
        }

        if let Some(matched_card) = proj_cards.iter().copied().find(|c| {
            c.checkout()
                .is_some_and(|co| self.paths_match(req, co.path))
        }) && let Some(co) = matched_card.checkout()
        {
            let active = active_matches(co.path);
            let mut resolved = Self::build_project_checkout(
                project,
                co.path.to_owned(),
                None,
                false,
                (!active.is_empty()).then_some(&active),
                None,
            );
            // If an archived (non-removed) card was explicitly matched, preserve its attribution.
            if active.is_empty() {
                resolved.kind = ProjectCheckoutKind::Card;
                resolved.card_id = Some(matched_card.id.clone());
                resolved.branch = non_empty_trimmed(co.branch);
            }
            return Ok(Some(resolved));
        }

        // Lazy fallback for external Git worktrees created outside Canban.
        let git_wts = self.list_git_worktrees(Path::new(&project.directory));
        if let Some(gw) = self.find_matching_path(req, &git_wts, |w| &w.path) {
            return Ok(Some(ProjectCheckout {
                kind: ProjectCheckoutKind::ExternalWorktree,
                path: gw.path.clone(),
                branch: non_empty_trimmed(gw.branch.as_deref()),
                card_id: None,
                managed_worktree_id: None,
            }));
        }

        Ok(None)
    }

    /// Finds the most specific `(Project, ProjectCheckout)` whose canonical root contains `cwd`
    /// (component-boundary safe). Handles nested external worktrees (e.g. `<project>/.worktrees/ext`)
    /// without being shadowed by `project.directory`.
    pub fn find_project_checkout_containing(
        &self,
        projects: &[Project],
        cards: &[Card],
        managed: &[ManagedWorktree],
        cwd: &str,
    ) -> Option<(Project, ProjectCheckout)> {
        let cwd_trimmed = cwd.trim();
        if cwd_trimmed.is_empty() {
            return None;
        }
        let cwd_canon = self.canonical_or_raw(cwd_trimmed);

        // Only fast-path on an exact canonical match with a project root (never a prefix match,
        // because a nested external worktree inside `project.directory` would be shadowed).
        for proj in projects {
            let proj_canon = self.canonical_or_raw(&proj.directory);
            if cwd_canon == proj_canon {
                let active: Vec<&Card> = cards
                    .iter()
                    .filter(|c| {
                        c.project_id == proj.id
                            && c.removed_at.is_none()
                            && c.active()
                            && c.checkout()
                                .is_some_and(|co| self.canonical_or_raw(co.path) == proj_canon)
                    })
                    .collect();
                let managed_hit = managed.iter().find(|w| {
                    w.project_id == proj.id
                        && !w.path.trim().is_empty()
                        && self.canonical_or_raw(&w.path) == proj_canon
                });
                let co = Self::build_project_checkout(
                    proj,
                    proj.directory.clone(),
                    None,
                    true,
                    (!active.is_empty()).then_some(&active),
                    managed_hit,
                );
                return Some((proj.clone(), co));
            }
        }

        // Full check across all candidate projects using live `list_project_checkouts`, selecting
        // the longest canonical component-prefix match.
        let mut best: Option<(usize, usize, Project, ProjectCheckout)> = None;
        for proj in projects {
            for co in self.list_project_checkouts(proj, cards, managed) {
                let co_canon = self.canonical_or_raw(&co.path);
                if cwd_canon.starts_with(&co_canon) {
                    let comp_len = co_canon.components().count();
                    let byte_len = co_canon.as_os_str().len();
                    let is_better = best.as_ref().is_none_or(|(bc, bb, _, _)| {
                        comp_len > *bc || (comp_len == *bc && byte_len > *bb)
                    });
                    if is_better {
                        best = Some((comp_len, byte_len, proj.clone(), co));
                    }
                }
            }
        }

        best.map(|(_, _, proj, co)| (proj, co))
    }
}
