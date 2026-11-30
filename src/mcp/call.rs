//! Tool dispatch: parse, validate, run under the time limit, cap, audit.

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use rmcp::model::JsonObject;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{audit, tools, McpServer};
use crate::commands::views::view_by_name;
use crate::commands::{
    can_i::CanI, check_name, configcheck, configmap, describe, endpoints, events::NamespaceEvents,
    exec, imagecheck::ImageCheck, istio_sidecar, labels, logs, namespaces, pods, rollout, search,
    secret, summary::NamespaceSummary, warnings::Warnings, whois::WhoIs, Command, Output,
};
use crate::config::ClusterClient;
use crate::view::render_json_string;

pub const MAX_RESULT_BYTES: usize = 262_144;
const DEFAULT_TAIL_LINES: i64 = 500;
const MAX_TAIL_LINES: i64 = 10_000;
const TRUNCATED: &str = "[truncated: result exceeded 256 KiB]";

#[derive(Clone, Copy)]
pub enum Keep {
    Head,
    Tail,
}

/// Cut `text` to [`MAX_RESULT_BYTES`], saying so inside the limit.
pub fn cap(text: String, keep: Keep) -> String {
    if text.len() <= MAX_RESULT_BYTES {
        return text;
    }
    let room = MAX_RESULT_BYTES - TRUNCATED.len() - 1;
    match keep {
        Keep::Head => {
            let end = (0..=room).rev().find(|i| text.is_char_boundary(*i));
            format!("{}\n{TRUNCATED}", &text[..end.unwrap_or(0)])
        }
        Keep::Tail => {
            let start = (text.len() - room..=text.len()).find(|i| text.is_char_boundary(*i));
            format!("{TRUNCATED}\n{}", &text[start.unwrap_or(text.len())..])
        }
    }
}

/// An `Err` becomes an MCP tool error.
pub async fn call(server: &McpServer, name: &str, args: JsonObject) -> Result<String> {
    let field = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or("");
    let context = field("context").to_string();
    let namespace = field("namespace").to_string();
    let target = [
        "pod",
        "name",
        "deployment",
        "service",
        "name_filter",
        "term",
        "ip",
        "filter",
    ]
    .iter()
    .map(|key| field(key))
    .find(|v| !v.is_empty())
    .unwrap_or("")
    .to_string();
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_string);
    let keep = match name {
        "logs" => Keep::Tail,
        _ => Keep::Head,
    };

    let log_audit = |outcome: &str| {
        eprintln!(
            "{}",
            audit::audit_line(
                name,
                &context,
                &namespace,
                &target,
                command.as_deref(),
                outcome
            )
        )
    };
    // A change is recorded before it runs: a shutdown can cut off the outcome.
    if tools::is_enabled(name, &server.opts) && !tools::is_read_only(name) {
        log_audit("started");
    }

    let limit = server.opts.call_timeout;
    let result = match tokio::time::timeout(limit, dispatch(server, name, args)).await {
        Ok(result) => result,
        Err(_) if tools::is_read_only(name) => Err(anyhow!("timed out after {limit:?}")),
        Err(_) => Err(anyhow!(
            "timed out after {limit:?}; the operation may still complete in the cluster"
        )),
    };

    log_audit(if result.is_ok() { "ok" } else { "error" });
    result
        .map(|text| cap(text, keep))
        .map_err(|err| anyhow!(cap(format!("{err:#}"), keep)))
}

fn parse<T: DeserializeOwned>(args: JsonObject) -> Result<T> {
    serde_json::from_value(Value::Object(args)).context("invalid arguments")
}

fn cluster<'a>(server: &'a McpServer, context: &str) -> Result<&'a ClusterClient> {
    server
        .registry
        .get(context)
        .ok_or_else(|| anyhow!("context {context:?} not found"))
}

/// Resolve the context and validate every name that goes into an API path.
fn target<'a>(
    server: &'a McpServer,
    context: &str,
    names: &[(&str, &str)],
) -> Result<&'a ClusterClient> {
    let cluster = cluster(server, context)?;
    for (kind, name) in names {
        check_name(kind, name)?;
    }
    Ok(cluster)
}

fn render(output: Output) -> String {
    match output {
        Output::Text(text) => text,
        other => render_json_string(&other),
    }
}

async fn run(cmd: &dyn Command, cluster: &ClusterClient, args: &[&str]) -> Result<String> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    Ok(render(cmd.run(cluster, &args).await?))
}

/// The `pods` table without its list-position column, which no tool accepts.
fn without_index(output: Output) -> Output {
    match output {
        Output::Table {
            mut headers,
            mut rows,
        } => {
            headers.remove(0);
            for row in &mut rows {
                row.remove(0);
            }
            Output::Table { headers, rows }
        }
        other => other,
    }
}

fn one_of_pod_or_filter(pod: Option<String>, name_filter: Option<String>) -> Result<PodChoice> {
    match (pod, name_filter) {
        (Some(pod), None) => {
            check_name("pod", &pod)?;
            Ok(PodChoice::One(pod))
        }
        (None, Some(filter)) => {
            ensure!(
                !filter.is_empty(),
                "invalid arguments: `name_filter` must not be empty"
            );
            Ok(PodChoice::Matching(filter))
        }
        _ => bail!("invalid arguments: give exactly one of `pod` or `name_filter`"),
    }
}

enum PodChoice {
    One(String),
    Matching(String),
}

async fn dispatch(server: &McpServer, name: &str, args: JsonObject) -> Result<String> {
    // Hidden tools are refused here too, not just left out of the listing.
    if !tools::is_enabled(name, &server.opts) {
        bail!("unknown tool {name:?}");
    }
    match name {
        "list_contexts" => {
            parse::<tools::NoArgs>(args)?;
            Ok(serde_json::to_string_pretty(
                &server.registry.context_names(),
            )?)
        }
        "list_namespaces" => {
            let a: tools::InContext = parse(args)?;
            let c = target(server, &a.context, &[])?;
            run(&namespaces::NamespacesList, c, &["list"]).await
        }
        "pods" => {
            let a: tools::Pods = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.namespace)])?;
            let unhealthy = a.unhealthy.unwrap_or(false);
            let restarted = a.restarted.unwrap_or(false);
            let filter = match (&a.filter, unhealthy, restarted) {
                (None, false, false) => pods::PodsFilter::All,
                (Some(f), false, false) => pods::PodsFilter::Name(f),
                (None, true, false) => pods::PodsFilter::Unhealthy,
                (None, false, true) => pods::PodsFilter::Restarted,
                _ => bail!(
                    "invalid arguments: give at most one of `filter`, `unhealthy`, `restarted`"
                ),
            };
            let found = pods::list_pods(c, &a.namespace).await?;
            Ok(render(without_index(pods::pods_table(&found, filter))))
        }
        "logs" => {
            let a: tools::Logs = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.namespace)])?;
            if let Some(container) = &a.container {
                check_name("container", container)?;
            }
            let tail = a.tail_lines.unwrap_or(DEFAULT_TAIL_LINES);
            ensure!(
                (1..=MAX_TAIL_LINES).contains(&tail),
                "invalid arguments: `tail_lines` must be 1-{MAX_TAIL_LINES}"
            );
            let request = logs::TailRequest {
                previous: a.previous.unwrap_or(false),
                tail_lines: tail,
                filter: a.filter.as_deref(),
            };
            let container = a.container.as_deref();
            // Leaves room for the truncation and failure notes under the cap.
            let budget = MAX_RESULT_BYTES - 4096;
            let (text, dropped, failures) = match one_of_pod_or_filter(a.pod, a.name_filter)? {
                PodChoice::One(pod) => {
                    let log = logs::tail_log(c, &a.namespace, &pod, container, request, "", budget)
                        .await
                        .with_context(|| format!("reading logs for {pod}"))?;
                    (log.text, log.dropped, Vec::new())
                }
                PodChoice::Matching(f) => {
                    match logs::logs_matching(c, &a.namespace, &f, container, request, budget)
                        .await?
                    {
                        Some(all) => {
                            ensure!(
                                all.succeeded > 0 || all.failures.is_empty(),
                                "reading logs: {}",
                                all.failures.join("; ")
                            );
                            (all.text, all.dropped, all.failures)
                        }
                        None => return Ok(format!("No pods match {f:?} in {}", a.namespace)),
                    }
                }
            };
            let mut result = String::new();
            if dropped {
                result.push_str("[truncated: older lines dropped]\n");
            }
            result.push_str(&text);
            if !failures.is_empty() {
                result.push_str(&format!("[incomplete: {}]\n", failures.join("; ")));
            }
            Ok(result)
        }
        "labels" => {
            let a: tools::Labels = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.namespace)])?;
            Ok(render(match one_of_pod_or_filter(a.pod, a.name_filter)? {
                PodChoice::One(pod) => {
                    labels::labels_of(&pods::find_pod(c, &a.namespace, &pod).await?)
                }
                PodChoice::Matching(f) => labels::labels_matching(c, &a.namespace, &f).await?,
            }))
        }
        "describe" | "configcheck" | "istio_sidecar" => {
            let a: tools::OnPod = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("pod", &a.pod)],
            )?;
            let pod = pods::find_pod(c, &a.namespace, &a.pod).await?;
            Ok(render(match name {
                "describe" => describe::describe_with_events(c, &a.namespace, &pod).await?,
                "configcheck" => configcheck::check_refs(c, &a.namespace, &pod).await?,
                _ => istio_sidecar::check_sidecar(c, &a.namespace, &pod).await?,
            }))
        }
        "events" | "summary" => {
            let a: tools::InNamespace = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.namespace)])?;
            let namespace = a.namespace;
            if name == "events" {
                run(&NamespaceEvents { namespace }, c, &[name]).await
            } else {
                run(&NamespaceSummary { namespace }, c, &[name]).await
            }
        }
        "endpoints" => {
            let a: tools::OnService = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("service", &a.service)],
            )?;
            endpoints::fetch_endpoints(c, &a.namespace, &a.service)
                .await?
                .map(render)
                .ok_or_else(|| anyhow!("no endpoints for service {:?}", a.service))
        }
        "configmap" | "secret" => {
            let a: tools::Named = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("object", &a.name)],
            )?;
            let found = if name == "configmap" {
                configmap::fetch_configmap(c, &a.namespace, &a.name).await?
            } else {
                secret::fetch_secret(c, &a.namespace, &a.name).await?
            };
            found
                .map(render)
                .ok_or_else(|| anyhow!("{name} {:?} not found in {}", a.name, a.namespace))
        }
        "imagecheck" | "rollout" => {
            let a: tools::OnDeployment = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("deployment", &a.deployment)],
            )?;
            if name == "imagecheck" {
                let cmd = ImageCheck {
                    namespace: a.namespace,
                };
                return run(&cmd, c, &[name, &a.deployment]).await;
            }
            let (settled, message) =
                rollout::wait_for_rollout(c, &a.namespace, &a.deployment).await?;
            ensure!(settled, "{message}");
            Ok(message)
        }
        "can_i" => {
            let a: tools::CanI = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.namespace)])?;
            let cmd = CanI {
                namespace: a.namespace,
            };
            run(&cmd, c, &["can-i", &a.verb, &a.resource]).await
        }
        "search" => {
            let a: tools::Search = parse(args)?;
            let c = target(server, &a.context, &[])?;
            let found = search::search_namespaces(c, &a.term).await?;
            ensure!(
                found.searched == 0 || found.unreadable.len() < found.searched,
                "could not list pods in any namespace: {}",
                found.unreadable.join(", ")
            );
            let rows: Vec<[String; 1]> = found.hits.into_iter().map(|n| [n]).collect();
            let mut result = render(Output::table(["Namespace"], rows));
            if !found.unreadable.is_empty() {
                result.push_str(&format!(
                    "\n[incomplete: could not list pods in {}]",
                    found.unreadable.join(", ")
                ));
            }
            Ok(result)
        }
        "whois" => {
            let a: tools::Whois = parse(args)?;
            let c = target(server, &a.context, &[])?;
            run(&WhoIs, c, &[name, &a.ip]).await
        }
        "warnings" => {
            let a: tools::InContext = parse(args)?;
            let c = target(server, &a.context, &[])?;
            run(&Warnings, c, &[name]).await
        }
        "view" => {
            let a: tools::View = parse(args)?;
            let c = target(server, &a.context, &[])?;
            let view = view_by_name(&a.name).ok_or_else(|| anyhow!("unknown view {:?}", a.name))?;
            let mut view_args = vec![a.name.as_str()];
            if a.name == "describe-node" {
                let node = a
                    .filter
                    .as_deref()
                    .context("invalid arguments: describe-node needs `filter` (the node name)")?;
                check_name("node", node)?;
            }
            view_args.extend(a.filter.as_deref());
            run(view.as_ref(), c, &view_args).await
        }
        "create_namespace" | "delete_namespace" => {
            let a: tools::NamespaceName = parse(args)?;
            let c = target(server, &a.context, &[("namespace", &a.name)])?;
            if name == "create_namespace" {
                ensure!(
                    namespaces::create_namespace(c, &a.name).await?,
                    "namespace {:?} already exists",
                    a.name
                );
                Ok(format!("namespace/{} created", a.name))
            } else {
                ensure!(
                    namespaces::delete_namespace(c, &a.name).await?,
                    "namespace {:?} not found",
                    a.name
                );
                Ok(format!("namespace/{} deletion requested", a.name))
            }
        }
        "delete_pod" => {
            let a: tools::OnPod = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("pod", &a.pod)],
            )?;
            pods::delete_pod(c, &a.namespace, &a.pod).await?;
            Ok(format!("pod/{} deleted", a.pod))
        }
        "exec" => {
            let a: tools::Exec = parse(args)?;
            let c = target(
                server,
                &a.context,
                &[("namespace", &a.namespace), ("pod", &a.pod)],
            )?;
            let pod = pods::find_pod(c, &a.namespace, &a.pod).await?;
            if let Some(wanted) = &a.container {
                ensure!(
                    pod.spec
                        .iter()
                        .flat_map(|s| &s.containers)
                        .any(|container| &container.name == wanted),
                    "container {wanted:?} not found in pod {:?}",
                    a.pod
                );
            }
            // One byte over the cap, so `cap` marks the result as truncated.
            let result = exec::run_exec(
                c,
                &a.namespace,
                &a.pod,
                a.container.as_deref(),
                &a.command,
                MAX_RESULT_BYTES + 1,
            )
            .await?;
            if let Some(failure) = result.failure {
                bail!("command failed: {failure}\n{}", result.output);
            }
            Ok(result.output)
        }
        _ => bail!("unknown tool {name:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClusterRegistry;
    use crate::mcp::McpOptions;
    use std::time::Duration;

    #[test]
    fn cap_keeps_the_requested_end_within_the_limit() {
        let text = format!("START{}END", "é".repeat(MAX_RESULT_BYTES));
        let head = cap(text.clone(), Keep::Head);
        let tail = cap(text, Keep::Tail);
        assert!(head.len() <= MAX_RESULT_BYTES);
        assert!(head.starts_with("START") && head.contains("truncated"));
        assert!(tail.len() <= MAX_RESULT_BYTES);
        assert!(tail.ends_with("END") && tail.contains("truncated"));
        assert_eq!(cap("short".into(), Keep::Head), "short");
    }

    #[tokio::test]
    async fn slow_cluster_times_out_without_blocking_others() {
        // Accepts connections (via the backlog) and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config"),
            format!(
                "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster: {{ server: \"http://{}\" }}\ncontexts:\n- name: a\n  context: {{ cluster: c, user: u }}\nusers:\n- name: u\n  user: {{ token: t }}\n",
                silent.local_addr().unwrap()
            ),
        )
        .unwrap();
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server = McpServer::new(
            ClusterRegistry::discover(dir.path()).await.unwrap(),
            McpOptions {
                allow_write: true,
                allow_exec: false,
                call_timeout: Duration::from_millis(200),
            },
        );
        let args = |json: serde_json::Value| json.as_object().unwrap().clone();
        let (slow, quick) = tokio::join!(
            call(
                &server,
                "list_namespaces",
                args(serde_json::json!({"context": "a"}))
            ),
            call(&server, "list_contexts", args(serde_json::json!({}))),
        );
        assert!(quick.is_ok());
        assert!(slow.unwrap_err().to_string().contains("timed out"));
        let write = call(
            &server,
            "delete_pod",
            args(serde_json::json!({"context": "a", "namespace": "n", "pod": "p"})),
        )
        .await
        .unwrap_err();
        assert!(write.to_string().contains("may still complete"), "{write}");
    }
}
