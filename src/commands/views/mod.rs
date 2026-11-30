//! Read-only cluster reports.
//!
//! Every view takes an optional `args[1]` substring filter on the resource
//! name. `ingress` uses `networking.k8s.io/v1` (migration.md O5 fix); `usage`
//! parses quantities via [`crate::domain::quantity`] (O4 fix).

mod cronjob;
mod daemonset;
mod deploy;
mod flagger;
mod hpa;
mod ingress;
mod istio;
mod job;
mod node_describe;
mod nodes;
mod pdb;
mod pod_resources;
mod pvc;
mod statefulset;
mod taints;
mod usage;

pub use cronjob::CronJobView;
pub use daemonset::DaemonSetView;
pub use deploy::DeployView;
pub use flagger::CanaryView;
pub use hpa::HpaView;
pub use ingress::IngressView;
pub use istio::{
    IstioAuthzView, IstioDestinationRulesView, IstioGatewaysView, IstioPeerAuthView,
    IstioVirtualServicesView,
};
pub use job::JobView;
pub use node_describe::NodeDescribe;
pub use nodes::NodesView;
pub use pdb::PdbView;
pub use pod_resources::PodResourcesView;
pub use pvc::PvcView;
pub use statefulset::StatefulsetView;
pub use taints::TaintsView;
pub use usage::UsageView;

use super::Command;

pub(crate) const VIEW_NAMES: [&str; 20] = [
    "deploy",
    "stateful",
    "daemonsets",
    "jobs",
    "cronjobs",
    "hpa",
    "pdb",
    "pvc",
    "resources",
    "usage",
    "ingress",
    "nodes",
    "describe-node",
    "taints",
    "istio-vs",
    "istio-dr",
    "istio-gw",
    "istio-pa",
    "istio-authz",
    "canary",
];

pub(crate) fn view_by_name(name: &str) -> Option<Box<dyn Command>> {
    Some(match name {
        "deploy" => Box::new(DeployView),
        "stateful" => Box::new(StatefulsetView),
        "daemonsets" => Box::new(DaemonSetView),
        "jobs" => Box::new(JobView),
        "cronjobs" => Box::new(CronJobView),
        "hpa" => Box::new(HpaView),
        "pdb" => Box::new(PdbView),
        "pvc" => Box::new(PvcView),
        "resources" => Box::new(PodResourcesView),
        "usage" => Box::new(UsageView),
        "ingress" => Box::new(IngressView),
        "nodes" => Box::new(NodesView),
        "describe-node" => Box::new(NodeDescribe),
        "taints" => Box::new(TaintsView),
        "istio-vs" => Box::new(IstioVirtualServicesView),
        "istio-dr" => Box::new(IstioDestinationRulesView),
        "istio-gw" => Box::new(IstioGatewaysView),
        "istio-pa" => Box::new(IstioPeerAuthView),
        "istio-authz" => Box::new(IstioAuthzView),
        "canary" => Box::new(CanaryView),
        _ => return None,
    })
}

/// The `args[1]` name filter, if present.
pub(crate) fn name_filter(args: &[String]) -> Option<&str> {
    args.get(1).map(String::as_str)
}

pub(crate) fn passes(filter: Option<&str>, name: &str) -> bool {
    match filter {
        Some(f) => name.contains(f),
        None => true,
    }
}

#[cfg(test)]
mod view_name_tests {
    use super::*;

    #[test]
    fn every_view_name_resolves_to_that_view() {
        assert!(VIEW_NAMES
            .iter()
            .all(|n| view_by_name(n).is_some_and(|v| v.name() == *n)));
    }
}
