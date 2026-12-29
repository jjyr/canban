use anyhow::{Result, ensure};
use canban_types::{Card, Project, Workflow, id, now};
pub mod github;
mod lifecycle;
pub mod order;
pub use lifecycle::{remove, remove_at};
/// One transactional insertion path for local creation and external intake.
pub fn create(
    db: canban_storage::Db<'_>,
    project: &Project,
    title: &str,
    body: &str,
    actor: &str,
) -> Result<Card> {
    create_at(db, project, title, body, actor, now())
}
/// Pure clock-injected variant of [`create`].
pub fn create_at(
    db: canban_storage::Db<'_>,
    project: &Project,
    title: &str,
    body: &str,
    actor: &str,
    now_ms: u64,
) -> Result<Card> {
    CardDraft::new(title, body, actor, now_ms).insert(db, project)
}
/// Create a Card with an optional client-supplied identifier (`1..=64` `[A-Za-z0-9_-]`).
pub fn create_with_id(
    db: canban_storage::Db<'_>,
    project: &Project,
    title: &str,
    body: &str,
    actor: &str,
    explicit_id: Option<&str>,
) -> Result<Card> {
    create_with_id_at(db, project, title, body, actor, explicit_id, now())
}
/// Pure clock-injected variant of [`create_with_id`].
pub fn create_with_id_at(
    db: canban_storage::Db<'_>,
    project: &Project,
    title: &str,
    body: &str,
    actor: &str,
    explicit_id: Option<&str>,
    now_ms: u64,
) -> Result<Card> {
    CardDraft::new(title, body, actor, now_ms)
        .with_explicit_id(explicit_id)
        .insert(db, project)
}
/// Intake can supply an append rank from its transaction-local Board index.
pub(crate) fn create_ranked_at(
    db: canban_storage::Db<'_>,
    project: &Project,
    title: &str,
    body: &str,
    actor: &str,
    rank: Option<i64>,
    now_ms: u64,
) -> Result<Card> {
    CardDraft::new(title, body, actor, now_ms)
        .with_rank(rank)
        .insert(db, project)
}

struct CardDraft<'a> {
    title: &'a str,
    body: &'a str,
    actor: &'a str,
    rank: Option<i64>,
    explicit_id: Option<&'a str>,
    now_ms: u64,
}

impl<'a> CardDraft<'a> {
    fn new(title: &'a str, body: &'a str, actor: &'a str, now_ms: u64) -> Self {
        Self {
            title,
            body,
            actor,
            rank: None,
            explicit_id: None,
            now_ms,
        }
    }

    fn with_rank(mut self, rank: Option<i64>) -> Self {
        self.rank = rank;
        self
    }

    fn with_explicit_id(mut self, explicit_id: Option<&'a str>) -> Self {
        self.explicit_id = explicit_id;
        self
    }

    fn insert(self, db: canban_storage::Db<'_>, project: &Project) -> Result<Card> {
        if let Some(custom_id) = self.explicit_id {
            ensure!(
                canban_types::is_valid_client_id(custom_id),
                "Invalid Card ID: expected 1..=64 ASCII alphanumeric, '_' or '-' characters"
            );
            ensure!(
                db.get::<Card>(custom_id).is_err(),
                "Card '{custom_id}' already exists"
            );
        }
        let number = db.counter(&format!("cards:{}", project.id))?;
        let mut c = card_at(project, number, self.title, self.body, self.now_ms)?;
        if let Some(custom_id) = self.explicit_id {
            c.id = custom_id.to_owned();
        }
        if let Some(rank) = self.rank {
            c.board_order = Some(rank);
        } else {
            order::place(db, &mut c, None)?;
        }
        db.save(&c)?;
        db.append(canban_timeline::event_at(
            &c.project_id,
            &c.id,
            "card.created",
            self.actor,
            "Card created",
            serde_json::json!({"title":c.title,"body":c.body}),
            self.now_ms,
        ))?;
        Ok(c)
    }
}
pub fn project(name: &str, directory: &str, workflow: Workflow) -> Result<Project> {
    project_at(name, directory, workflow, now())
}
/// Pure clock-injected variant of [`project`].
pub fn project_at(name: &str, directory: &str, workflow: Workflow, now_ms: u64) -> Result<Project> {
    ensure!(!name.trim().is_empty(), "Project name is required");
    ensure!(
        !directory.trim().is_empty(),
        "Project directory is required"
    );
    let path = std::path::Path::new(directory);
    ensure!(path.is_absolute(), "Project directory must be absolute");
    std::fs::create_dir_all(path)?;
    Ok(Project {
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: Default::default(),
        tags: Default::default(),
        id: id(),
        name: name.trim().into(),
        directory: std::fs::canonicalize(path)?.to_string_lossy().into_owned(),
        workflow,
        target_branch: None,
        autopilot_card_cap: None,
        created_at: now_ms,
    })
}
pub fn card(project: &Project, number: u64, title: &str, body: &str) -> Result<Card> {
    card_at(project, number, title, body, now())
}
/// Pure clock-injected variant of [`card`].
pub fn card_at(
    project: &Project,
    number: u64,
    title: &str,
    body: &str,
    now_ms: u64,
) -> Result<Card> {
    ensure!(!title.trim().is_empty(), "Card title is required");
    Ok(Card {
        schedule_source: None,
        source_trust: Some("local".into()),
        hold_auto_merge: false,
        github_links: Vec::new(),
        created_by: String::new(),
        content: Default::default(),
        removed_at: None,
        pull_request: None,
        pull_request_history: Vec::new(),
        delivery_mode: None,
        workspace: None,
        workspace_history: Vec::new(),
        id: id(),
        project_id: project.id.clone(),
        number,
        board_order: None,
        title: title.trim().into(),
        body: body.into(),
        context_notes: None,
        stage: "backlog".into(),
        revision: 1,
        attention: None,
        archived_at: None,
        archive: None,
        archive_error: None,
        worktree: None,
        branch: None,
        base_commit: None,
        human_gate: None,
        delivery: None,
        resolution: None,
        created_at: now_ms,
    })
}
pub fn check_revision(card: &Card, expected: u64) -> Result<()> {
    ensure!(
        card.revision == expected,
        "revision_conflict: expected revision {expected}, current revision {}; refresh and retry",
        card.revision
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_with_id_accepts_valid_id_and_rejects_invalid_or_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = canban_storage::Store::open(dir.path()).unwrap();
        let repo = dir.path().join("repo");
        let p = project("Test", repo.to_str().unwrap(), Workflow::default()).unwrap();
        store.write(|db| db.save(&p)).unwrap();

        let created = store
            .write(|db| {
                create_with_id(db, &p, "Client ID Card", "Body", "user", Some("abc_12-XYZ"))
            })
            .unwrap();
        assert_eq!(created.id, "abc_12-XYZ");
        assert_eq!(created.number, 1);

        let dup = store
            .write(|db| create_with_id(db, &p, "Duplicate", "", "user", Some("abc_12-XYZ")))
            .unwrap_err();
        assert!(dup.to_string().contains("already exists"));

        for bad in ["", "bad/id", "has space", &"a".repeat(65)] {
            let err = store
                .write(|db| create_with_id(db, &p, "Bad", "", "user", Some(bad)))
                .unwrap_err();
            assert!(err.to_string().contains("Invalid Card ID"), "{bad}: {err}");
        }
    }
}
