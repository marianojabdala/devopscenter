//! One stderr line per tool call. Written directly, not through `tracing`, so
//! `--log-level` cannot silence it.

use k8s_openapi::jiff::Timestamp;

/// Values are `{:?}`-quoted so caller-supplied text cannot add lines.
pub fn audit_line(
    tool: &str,
    context: &str,
    namespace: &str,
    target: &str,
    command: Option<&str>,
    outcome: &str,
) -> String {
    let command = command
        .map(|c| format!(" command={c:?}"))
        .unwrap_or_default();
    format!(
        "audit time={} tool={tool:?} context={context:?} namespace={namespace:?} \
         target={target:?}{command} outcome={outcome}",
        Timestamp::now()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_line_cannot_be_split_by_arguments() {
        let line = audit_line(
            "exec",
            "alpha",
            "ns",
            "web-0",
            Some("true\ntool=forged"),
            "ok",
        );
        assert_eq!(line.lines().count(), 1);
    }
}
