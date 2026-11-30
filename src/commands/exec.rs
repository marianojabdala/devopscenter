//! L4 `exec <pod>.<container> <cmd...>`.
//!
//! Non-interactive, matching the Python version: the command is wrapped in
//! `/bin/sh -c`, stdin is closed, combined stdout+stderr is returned.

use anyhow::{anyhow, Context as _, Result};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Status;
use kube::api::AttachParams;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::pods::{list_pods, pods_api, resolve};
use super::{Command, Output};
use crate::config::ClusterClient;

pub(crate) struct ExecResult {
    pub output: String,
    /// Why the command did not succeed, if it did not.
    pub failure: Option<String>,
}

/// Read into `buf`, giving up as soon as more than `max` bytes have arrived so
/// an endless command can neither exhaust memory nor hang the caller.
async fn read_capped(
    reader: Option<impl AsyncRead + Unpin>,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<(), Full> {
    if let Some(reader) = reader {
        // A read error ends the stream; what arrived is still returned.
        reader
            .take((max as u64).saturating_add(1))
            .read_to_end(buf)
            .await
            .ok();
    }
    if buf.len() > max {
        return Err(Full);
    }
    Ok(())
}

struct Full;

/// `full` means the output limit was hit and the connection was dropped.
fn failure_of(full: bool, status: Option<Status>) -> Option<String> {
    if full {
        return Some(
            "output exceeded the limit, so the command was disconnected; it may have been \
             interrupted and its exit status is unknown"
                .into(),
        );
    }
    match status {
        Some(s) if s.status.as_deref() == Some("Success") => None,
        Some(s) => Some(s.message.unwrap_or_else(|| "command failed".into())),
        None => Some("the cluster reported no exit status".into()),
    }
}

pub(crate) async fn run_exec(
    ctx: &ClusterClient,
    namespace: &str,
    pod_name: &str,
    container: Option<&str>,
    command: &str,
    max_bytes: usize,
) -> Result<ExecResult> {
    let mut params = AttachParams::default()
        .stdin(false)
        .stdout(true)
        .stderr(true)
        .tty(false);
    if let Some(c) = container {
        params = params.container(c);
    }

    let mut proc = pods_api(ctx, namespace)
        .exec(pod_name, ["/bin/sh", "-c", command], &params)
        .await
        .with_context(|| format!("exec in {pod_name}"))?;

    let status = proc.take_status();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let full = tokio::try_join!(
        read_capped(proc.stdout(), &mut out, max_bytes),
        read_capped(proc.stderr(), &mut err, max_bytes),
    )
    .is_err();

    out.append(&mut err);
    out.truncate(max_bytes);

    let status = if full {
        proc.abort();
        None
    } else {
        let status = match status {
            Some(status) => status.await,
            None => None,
        };
        proc.join().await.ok();
        status
    };
    let failure = failure_of(full, status);

    Ok(ExecResult {
        output: String::from_utf8_lossy(&out).into_owned(),
        failure,
    })
}

/// An empty answer must not hide a failure (a container without `/bin/sh`
/// reports it only through the exit status).
fn repl_text(result: ExecResult) -> String {
    let mut text = result.output;
    match result.failure {
        Some(failure) => {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("[exec failed: {failure}]"));
        }
        None if text.is_empty() => text.push_str("(command succeeded with no output)"),
        None => {}
    }
    text
}

pub struct PodExec {
    pub namespace: String,
}

#[async_trait::async_trait]
impl Command for PodExec {
    fn name(&self) -> &'static str {
        "exec"
    }
    fn help(&self) -> &'static str {
        "Execute a command in the selected container"
    }
    async fn run(&self, ctx: &ClusterClient, args: &[String]) -> Result<Output> {
        if args.len() < 3 {
            return Ok(Output::Text(
                "usage: exec <pod>.<container> <command...>".into(),
            ));
        }
        let selector = &args[1];
        let user_cmd = args[2..].join(" ");

        let pods = list_pods(ctx, &self.namespace).await?;
        let (pod, container) = resolve(&pods, selector)?;
        let pod_name = pod
            .metadata
            .name
            .clone()
            .ok_or_else(|| anyhow!("pod has no name"))?;

        let result = run_exec(
            ctx,
            &self.namespace,
            &pod_name,
            container.as_deref(),
            &user_cmd,
            usize::MAX,
        )
        .await?;
        Ok(Output::Text(repl_text(result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repl_shows_why_a_command_failed_and_says_when_it_printed_nothing() {
        let text = |output: &str, failure: Option<&str>| {
            repl_text(ExecResult {
                output: output.into(),
                failure: failure.map(Into::into),
            })
        };
        assert_eq!(text("a\n", None), "a\n");
        assert_eq!(text("", None), "(command succeeded with no output)");
        assert_eq!(text("", Some("no /bin/sh")), "[exec failed: no /bin/sh]");
        assert_eq!(text("a\n", Some("exit 2")), "a\n[exec failed: exit 2]");
    }

    #[test]
    fn cut_off_output_is_a_failure_with_unknown_status() {
        let failure = failure_of(true, None).unwrap();
        assert!(failure.contains("status is unknown"), "{failure}");
    }

    #[tokio::test]
    async fn read_capped_stops_an_endless_stream() {
        let mut buf = Vec::new();
        let full = read_capped(Some(tokio::io::repeat(b'y')), &mut buf, 1024).await;
        assert!(full.is_err());
        assert_eq!(buf.len(), 1025);
    }

    #[tokio::test]
    async fn read_capped_keeps_short_output_whole() {
        let mut buf = Vec::new();
        assert!(read_capped(Some(&b"ok"[..]), &mut buf, usize::MAX)
            .await
            .is_ok());
        assert_eq!(buf, b"ok");
    }
}
