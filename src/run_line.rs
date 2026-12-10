use crate::json::Value;
use std::collections::VecDeque;

pub const STOPPED: i32 = 76;
const SUPERSEDED_PER_LINE: usize = 32;

#[derive(Clone)]
pub struct Revision {
    pub line: String,
    pub commit: String,
}

impl Revision {
    pub fn parse(line: Option<String>, commit: Option<String>) -> Result<Option<Self>, String> {
        match (line, commit) {
            (None, None) => Ok(None),
            (Some(line), Some(commit)) => {
                validate_line(&line)?;
                validate_commit(&commit)?;
                Ok(Some(Self {
                    line,
                    commit: commit.to_ascii_lowercase(),
                }))
            }
            _ => Err("line and commit must be supplied together".into()),
        }
    }
}

pub struct LineCommits {
    current: String,
    /// Full superseded commit and the first eight digits of its replacement.
    superseded: VecDeque<(String, String)>,
}

impl LineCommits {
    pub fn new(commit: &str) -> Self {
        Self {
            current: commit.to_string(),
            superseded: VecDeque::new(),
        }
    }

    pub fn submit(&mut self, revision: &Revision) -> Result<(), String> {
        if let Some((commit, replacement)) = self
            .superseded
            .iter()
            .find(|(commit, _)| commit == &revision.commit)
        {
            return Err(format!(
                "{} was replaced by {replacement} on {}",
                &commit[..8],
                revision.line
            ));
        }
        if self.current != revision.commit {
            let previous = std::mem::replace(&mut self.current, revision.commit.clone());
            if self.superseded.len() == SUPERSEDED_PER_LINE {
                self.superseded.pop_front();
            }
            self.superseded
                .push_back((previous, revision.commit[..8].to_string()));
        }
        Ok(())
    }
}

pub fn validate_line(line: &str) -> Result<(), &'static str> {
    if line
        .split_once(':')
        .is_some_and(|(repo, branch)| !repo.is_empty() && !branch.is_empty())
        && line
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-/:".contains(&c))
    {
        Ok(())
    } else {
        Err("line must be <repo>:<branch> using only letters, digits and ._-/:")
    }
}

pub fn validate_commit(commit: &str) -> Result<(), &'static str> {
    if commit.len() == 40 && commit.bytes().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("commit must be 40 hexadecimal digits")
    }
}

pub fn field(request: &Value, name: &str) -> Result<Option<String>, String> {
    match request.get(name) {
        None => Ok(None),
        Some(Value::Str(value)) => Ok(Some(value.clone())),
        _ => Err(format!("{name} must be a string")),
    }
}
