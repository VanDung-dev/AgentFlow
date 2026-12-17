use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorCode, Result};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub validation: Validation,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    pub tasks: Vec<Task>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Validation {
    pub base_image: String,
    pub build_script: String,
    pub test_script: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    pub worker: String,
    pub description: String,
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub requires_source: Vec<String>,
    pub scope: Vec<String>,
    #[serde(default = "priority")]
    pub priority: u8,
}

fn priority() -> u8 {
    50
}

impl Plan {
    pub(super) fn load(path: &Path) -> Result<Self> {
        const LIMIT: u64 = 128 * 1024;
        if !fs::metadata(path).is_ok_and(|info| info.is_file() && info.len() <= LIMIT) {
            return Err(invalid(
                "The plan must be a readable TOML file up to 128 KiB.",
            ));
        }
        let mut buffer = String::new();
        fs::File::open(path)
            .and_then(|file| file.take(LIMIT + 1).read_to_string(&mut buffer))
            .map_err(|_| invalid("Could not read the plan as UTF-8."))?;
        if buffer.len() as u64 > LIMIT {
            return Err(invalid("The plan exceeds 128 KiB."));
        }
        let plan: Self = toml::from_str(&buffer)
            .map_err(|_| invalid("Invalid task-plan TOML or unsupported field."))?;
        plan.check()?;
        Ok(plan)
    }

    fn check(&self) -> Result<()> {
        if !(1..=32).contains(&self.tasks.len()) {
            return Err(invalid("A plan must contain between 1 and 32 tasks."));
        }
        let build = &self.validation.build_script;
        let test = &self.validation.test_script;
        if !safe_path(build)
            || !safe_path(test)
            || !valid_image(&self.validation.base_image)
            || self.protected_paths.iter().any(|p| !safe_path(p))
        {
            return Err(invalid(
                "Validation requires a full sha256 image ID and safe, relative script and protection paths.",
            ));
        }
        let protected: Vec<_> = self.protected_paths.iter().chain([build, test]).collect();
        let mut tasks = BTreeMap::new();
        let mut workers = BTreeSet::new();
        for task in &self.tasks {
            let correct_worker = task.worker.strip_prefix("worker-").is_some_and(|suffix| {
                suffix.len() == 2 && suffix.bytes().all(|b| b.is_ascii_digit())
            });
            if !valid_id(&task.id)
                || tasks.insert(task.id.as_str(), task).is_some()
                || !correct_worker
                || !workers.insert(&task.worker)
            {
                return Err(invalid(
                    "Tasks need unique identifiers and distinct AgentFlow workers.",
                ));
            }
            if task.description.trim().is_empty()
                || task.description.len() > 8192
                || task.acceptance.is_empty()
                || task.acceptance.len() > 16
                || task
                    .acceptance
                    .iter()
                    .any(|a| a.trim().is_empty() || a.len() > 2048)
                || task.scope.is_empty()
                || task.scope.len() > 32
                || task.priority > 100
                || task.scope.iter().any(|scope| {
                    !safe_path(scope) || protected.iter().any(|path| overlaps(scope, path))
                })
            {
                return Err(invalid(
                    "A task has invalid acceptance criteria, priority, or modification scope. Protected paths and validation scripts are excluded.",
                ));
            }
        }
        for task in &self.tasks {
            let deps: BTreeSet<_> = task.depends_on.iter().collect();
            if deps.len() != task.depends_on.len()
                || deps.iter().any(|id| !tasks.contains_key(id.as_str()))
                || task.requires_source.iter().any(|id| !deps.contains(id))
            {
                return Err(invalid(
                    "Dependencies must name distinct existing tasks. Source prerequisites must also be dependencies.",
                ));
            }
            if transitive(task, &tasks).contains(task.id.as_str()) {
                return Err(invalid("Dependency cycle detected."));
            }
        }
        for (index, task) in self.tasks.iter().enumerate() {
            let ancestors = transitive(task, &tasks);
            for other in &self.tasks[index + 1..] {
                let collides = task
                    .scope
                    .iter()
                    .any(|a| other.scope.iter().any(|b| overlaps(a, b)));
                if collides
                    && !ancestors.contains(other.id.as_str())
                    && !transitive(other, &tasks).contains(task.id.as_str())
                {
                    return Err(invalid(
                        "Tasks with overlapping scopes require a dependency ordering.",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn transitive<'a>(task: &'a Task, tasks: &BTreeMap<&'a str, &'a Task>) -> BTreeSet<&'a str> {
    let mut pending: Vec<_> = task.depends_on.iter().map(String::as_str).collect();
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if seen.insert(id)
            && let Some(next) = tasks.get(id)
        {
            pending.extend(next.depends_on.iter().map(String::as_str));
        }
    }
    seen
}

fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
}

fn valid_image(image: &str) -> bool {
    image.strip_prefix("sha256:").is_some_and(|id| {
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(crate) fn within(child: &str, parent: &str) -> bool {
    child == parent
        || child
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn overlaps(a: &str, b: &str) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    within(&a, &b) || within(&b, &a)
}

pub(crate) fn safe_path(path: &str) -> bool {
    path.len() <= 240
        && path.split('/').all(|component| {
            let lower = component.to_ascii_lowercase();
            !component.is_empty()
                && !component.ends_with('.')
                && component
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                && !matches!(
                    lower.as_str(),
                    ".git"
                        | ".gitmodules"
                        | ".gitattributes"
                        | ".codex"
                        | ".agents"
                        | ".aws"
                        | ".ssh"
                        | ".npmrc"
                        | ".netrc"
                        | ".mcp.json"
                        | "auth.json"
                )
                && !lower.starts_with(".env")
                && !lower.ends_with(".pem")
                && !lower.ends_with(".key")
        })
}

pub(super) fn invalid(message: &'static str) -> Error {
    Error::new(ErrorCode::InvalidPlan, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_cycles_unknown_dependencies_and_unordered_overlap() {
        let task = |id: &str, worker: &str, scope: &str| Task {
            id: id.into(),
            worker: worker.into(),
            description: "Implement".into(),
            acceptance: vec!["Build".into()],
            depends_on: vec![],
            requires_source: vec![],
            scope: vec![scope.into()],
            priority: 50,
        };
        let mut plan = Plan {
            validation: Validation {
                base_image: format!("sha256:{}", "a".repeat(64)),
                build_script: "build.sh".into(),
                test_script: "test.sh".into(),
            },
            protected_paths: vec![],
            tasks: vec![
                task("a", "worker-01", "src"),
                task("b", "worker-02", "SRC/file.rs"),
            ],
        };
        assert!(plan.check().is_err());
        plan.tasks[1].depends_on.push("a".into());
        assert!(plan.check().is_ok());
        plan.tasks[0].depends_on.push("b".into());
        assert!(plan.check().is_err());
        plan.tasks[0].depends_on = vec!["missing".into()];
        assert!(plan.check().is_err());
        for path in [
            "/absolute",
            "../file",
            "nested/.GiT/config",
            "x/.env.local",
            "dir//file",
        ] {
            assert!(!safe_path(path));
        }
    }
}
