//! Rollout history, shown in the confirmation before an undo.

#[derive(Debug, PartialEq)]
pub struct Revision {
    pub number: u64,
    /// The `kubernetes.io/change-cause` annotation, when one was recorded.
    pub cause: Option<String>,
}

/// Rows of `kubectl rollout history`, oldest first.
pub fn parse_history(out: &str) -> Vec<Revision> {
    let mut revisions: Vec<Revision> = out
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let split = line.find(char::is_whitespace).unwrap_or(line.len());
            let number = line[..split].parse().ok()?;
            let cause = line[split..].trim();
            let cause = (!cause.is_empty() && cause != "<none>").then(|| cause.to_string());
            Some(Revision { number, cause })
        })
        .collect();
    revisions.sort_by_key(|r| r.number);
    revisions
}

/// "Roll Deployment/web in 'dev' back to revision 2 (nginx:1.26)? …"
pub fn undo_message(label: &str, context: &str, previous: (&Revision, Option<String>), current: (&Revision, Option<String>)) -> String {
    let describe = |(revision, images): (&Revision, Option<String>)| {
        let details: Vec<String> = images
            .map(|i| i.split_whitespace().collect::<Vec<_>>().join(", "))
            .filter(|i| !i.is_empty())
            .into_iter()
            .chain(revision.cause.clone())
            .collect();
        if details.is_empty() {
            format!("revision {}", revision.number)
        } else {
            format!("revision {} ({})", revision.number, details.join("; "))
        }
    };
    format!(
        "Roll {label} in '{context}' back to {}? It runs {} now.",
        describe(previous),
        describe(current)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_history() {
        let out = "deployment.apps/web \nREVISION  CHANGE-CAUSE\n1         <none>\n3         kubectl set image deploy/web web=nginx:1.27\n2         <none>\n\n";
        assert_eq!(
            parse_history(out),
            [
                Revision { number: 1, cause: None },
                Revision { number: 2, cause: None },
                Revision { number: 3, cause: Some("kubectl set image deploy/web web=nginx:1.27".into()) },
            ]
        );
    }

    #[test]
    fn describes_the_undo() {
        let previous = Revision { number: 2, cause: None };
        let current = Revision { number: 3, cause: Some("bump".into()) };
        assert_eq!(
            undo_message("Deployment/web", "dev", (&previous, Some("nginx:1.26 busybox".into())), (&current, None)),
            "Roll Deployment/web in 'dev' back to revision 2 (nginx:1.26, busybox)? It runs revision 3 (bump) now."
        );
    }
}
