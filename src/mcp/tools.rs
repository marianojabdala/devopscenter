//! The tool catalog: one argument struct per shape, from which both the
//! advertised JSON schema and the parsing are derived.

use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use schemars::{schema_for, JsonSchema, Schema};
use serde::Deserialize;

use super::McpOptions;
use crate::commands::views::VIEW_NAMES;

macro_rules! args {
    ($($name:ident { $($(#[doc = $doc:expr])* $field:ident: $ty:ty),* })*) => {$(
        #[derive(Debug, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            $($(#[doc = $doc])* pub $field: $ty,)*
        }
    )*};
}

args! {
    NoArgs {}
    InContext { context: String }
    InNamespace { context: String, namespace: String }
    Pods {
        context: String,
        namespace: String,
        /// Only pods whose name contains this.
        filter: Option<String>,
        unhealthy: Option<bool>,
        restarted: Option<bool>
    }
    Logs {
        context: String,
        namespace: String,
        /// Exact pod name. Give this or name_filter.
        pod: Option<String>,
        /// Every pod whose name contains this. Give this or pod.
        name_filter: Option<String>,
        container: Option<String>,
        /// Log of the previous, terminated container instance.
        previous: Option<bool>,
        /// Only lines containing this (case-insensitive).
        filter: Option<String>,
        /// Lines per container, 1-10000. Default 500.
        tail_lines: Option<i64>
    }
    Labels {
        context: String,
        namespace: String,
        /// Exact pod name. Give this or name_filter.
        pod: Option<String>,
        name_filter: Option<String>
    }
    OnPod {
        context: String,
        namespace: String,
        /// Exact pod name; list positions are not accepted.
        pod: String
    }
    OnService { context: String, namespace: String, service: String }
    Named { context: String, namespace: String, name: String }
    OnDeployment { context: String, namespace: String, deployment: String }
    CanI { context: String, namespace: String, verb: String, resource: String }
    Search { context: String, term: String }
    Whois { context: String, ip: String }
    View {
        context: String,
        name: String,
        /// Substring of the resource name; the node name for describe-node.
        filter: Option<String>
    }
    NamespaceName { context: String, name: String }
    Exec {
        context: String,
        namespace: String,
        pod: String,
        container: Option<String>,
        /// Run with `/bin/sh -c`, without stdin.
        command: String
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read,
    Add,
    Delete,
    Exec,
}

type Entry = (&'static str, &'static str, fn() -> Schema, Access);

fn entries() -> Vec<Entry> {
    use Access::{Add, Delete, Exec as Shell, Read};
    macro_rules! s {
        ($t:ty) => {
            || schema_for!($t)
        };
    }
    vec![
        ("list_contexts", "Clusters available", s!(NoArgs), Read),
        ("list_namespaces", "Namespaces", s!(InContext), Read),
        ("pods", "Pods and containers", s!(Pods), Read),
        ("logs", "Pod logs", s!(Logs), Read),
        ("labels", "Pod labels", s!(Labels), Read),
        ("describe", "Describe a pod", s!(OnPod), Read),
        (
            "configcheck",
            "Do the ConfigMaps/Secrets a pod references exist",
            s!(OnPod),
            Read,
        ),
        (
            "istio_sidecar",
            "Is the Istio sidecar injected",
            s!(OnPod),
            Read,
        ),
        ("events", "Namespace events", s!(InNamespace), Read),
        ("summary", "Namespace health", s!(InNamespace), Read),
        ("endpoints", "Pods behind a service", s!(OnService), Read),
        ("configmap", "ConfigMap content", s!(Named), Read),
        (
            "secret",
            "Secret keys and byte lengths, never values",
            s!(Named),
            Read,
        ),
        (
            "imagecheck",
            "Desired vs running images",
            s!(OnDeployment),
            Read,
        ),
        (
            "rollout",
            "Wait up to ~60s for a rollout",
            s!(OnDeployment),
            Read,
        ),
        ("can_i", "Is an action permitted", s!(CanI), Read),
        (
            "search",
            "Namespaces holding a matching pod",
            s!(Search),
            Read,
        ),
        ("whois", "Pod or service owning an IP", s!(Whois), Read),
        (
            "warnings",
            "Warning events, all namespaces",
            s!(InContext),
            Read,
        ),
        ("view", "Cluster-wide report", s!(View), Read),
        (
            "create_namespace",
            "Create a namespace",
            s!(NamespaceName),
            Add,
        ),
        (
            "delete_namespace",
            "Delete a namespace and everything in it",
            s!(NamespaceName),
            Delete,
        ),
        ("delete_pod", "Delete a pod", s!(OnPod), Delete),
        ("exec", "Run a command in a container", s!(Exec), Shell),
    ]
}

fn enabled(access: Access, opts: &McpOptions) -> bool {
    match access {
        Access::Read => true,
        Access::Add | Access::Delete => opts.allow_write,
        Access::Exec => opts.allow_exec,
    }
}

/// Whether `name` exists on a server started with `opts`.
pub fn is_enabled(name: &str, opts: &McpOptions) -> bool {
    entries()
        .iter()
        .any(|(n, _, _, access)| *n == name && enabled(*access, opts))
}

/// Unknown names count as read-only: they never reach a cluster.
pub fn is_read_only(name: &str) -> bool {
    entries()
        .iter()
        .all(|(n, _, _, access)| *n != name || *access == Access::Read)
}

pub fn catalog(opts: &McpOptions) -> Vec<Tool> {
    entries()
        .into_iter()
        .filter(|(_, _, _, access)| enabled(*access, opts))
        .map(|(name, description, schema, access)| {
            let mut schema: JsonObject = schema().as_object().cloned().unwrap_or_default();
            if name == "view" {
                schema["properties"]["name"]["enum"] = serde_json::json!(VIEW_NAMES);
            }
            let annotations = match access {
                Access::Read => ToolAnnotations::new().read_only(true),
                Access::Add => ToolAnnotations::new().read_only(false).destructive(false),
                Access::Delete | Access::Exec => {
                    ToolAnnotations::new().read_only(false).destructive(true)
                }
            };
            Tool::new(name, description, Arc::new(schema)).annotate(annotations)
        })
        .collect()
}
