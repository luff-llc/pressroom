use crate::json::Value;

pub const STOPPED: i32 = 76;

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
