//! How a command line names a member of a workspace.

/// Split a `project/group` qualified name on the first `/`. Both halves must be
/// non-empty; the group half may itself contain `/`.
pub(crate) fn parse_qualified(qualified: &str) -> Result<(&str, &str), String> {
    match qualified.split_once('/') {
        Some((project, rest)) if !project.is_empty() && !rest.is_empty() => Ok((project, rest)),
        _ => Err(format!(
            "malformed qualified name '{}': expected 'project/group'",
            qualified
        )),
    }
}

/// Resolve a routing target into `(project, bare_name)`. A structured `project`
/// field wins; otherwise the `field` string is parsed as `project/name` so the
/// CLI's `project/group` shorthand still routes. The same string thus works
/// against both a supervisor, which splits it, and a single daemon, which
/// treats it literally because it never calls this.
pub(crate) fn resolve_member_target(
    project: Option<String>,
    field: String,
) -> Result<(String, String), String> {
    match project {
        Some(p) if !p.is_empty() => Ok((p, field)),
        Some(_) => Err("empty project token".to_string()),
        None => parse_qualified(&field).map(|(p, rest)| (p.to_string(), rest.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_qualified_splits_on_first_slash() {
        assert_eq!(parse_qualified("a/b"), Ok(("a", "b")));
        // Group names may legally contain '/'; only the first split matters.
        assert_eq!(parse_qualified("proj/a/b"), Ok(("proj", "a/b")));
    }

    #[test]
    fn parse_qualified_rejects_malformed() {
        assert!(parse_qualified("nogroup").is_err());
        assert!(parse_qualified("/g").is_err());
        assert!(parse_qualified("p/").is_err());
    }

    #[test]
    fn resolve_member_target_prefers_field_then_shorthand() {
        // Structured field wins; the string stays a bare name.
        assert_eq!(
            resolve_member_target(Some("web".to_string()), "g".to_string()),
            Ok(("web".to_string(), "g".to_string()))
        );
        // No field: parse the `project/group` shorthand.
        assert_eq!(
            resolve_member_target(None, "web/g".to_string()),
            Ok(("web".to_string(), "g".to_string()))
        );
        // No field and no separator is rejected.
        assert!(resolve_member_target(None, "bare".to_string()).is_err());
    }
}
