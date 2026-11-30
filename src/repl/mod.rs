//! Nested interactive prompts: L0 top → L1 context picker → L2 context →
//! {L3 namespaces → L4 namespace ops | L3 search | L3 whois | L3 views}.
//!
//! The REPL knows nothing about Kubernetes types — it only drives
//! [`crate::commands`] and hands their [`Output`] to [`crate::view`].
//!
//! Phase 4: file-backed history, per-level + live-data Tab completion, and a
//! right-hand "toolbar" listing the level's commands.

mod completer;
mod prompt;

use anyhow::Result;
use reedline::{
    default_emacs_keybindings, ColumnarMenu, Emacs, FileBackedHistory, KeyCode, KeyModifiers,
    MenuBuilder, Reedline, ReedlineEvent, ReedlineMenu, Signal,
};

use crate::commands::{
    can_i::CanI,
    configcheck::ConfigCheck,
    configmap::ConfigMapShow,
    describe::PodDescribe,
    endpoints::ServiceEndpoints,
    events::NamespaceEvents,
    exec::PodExec,
    imagecheck::ImageCheck,
    istio_sidecar::IstioSidecarCheck,
    labels::PodLabels,
    logs::PodLogs,
    namespaces::{namespace_names, NamespaceCreate, NamespaceDelete, NamespacesList},
    pods::{PodDelete, PodsList},
    rollout::RolloutStatus,
    search::PodSearch,
    secret::SecretShow,
    summary::NamespaceSummary,
    views::{
        CanaryView, CronJobView, DaemonSetView, DeployView, HpaView, IngressView, IstioAuthzView,
        IstioDestinationRulesView, IstioGatewaysView, IstioPeerAuthView, IstioVirtualServicesView,
        JobView, NodeDescribe, NodesView, PdbView, PodResourcesView, PvcView, StatefulsetView,
        TaintsView, UsageView,
    },
    warnings::Warnings,
    whois::WhoIs,
    Command, Output,
};
use crate::config::{self, ClusterClient, ClusterRegistry};
use crate::view;
use completer::{Candidates, LevelCompleter};
use prompt::LevelPrompt;

enum Line {
    Text(String),
    /// Ctrl-C — abandon the line, stay in the loop (Python `KeyboardInterrupt`).
    Interrupted,
    /// Ctrl-D / read error — leave the level (Python `EOFError`).
    Eof,
}

/// Shared REPL state: the line editor plus the swappable completion word list.
struct Session {
    editor: Reedline,
    candidates: Candidates,
}

impl Session {
    fn new() -> Self {
        let candidates = Candidates::default();

        let history = history_path()
            .and_then(|path| FileBackedHistory::with_file(1000, path).ok())
            .map(Box::new);

        let mut keybindings = default_emacs_keybindings();
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".into()),
                ReedlineEvent::MenuNext,
            ]),
        );

        let mut editor = Reedline::create()
            .with_completer(Box::new(LevelCompleter::new(candidates.clone())))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                ColumnarMenu::default().with_name("completion_menu"),
            )))
            .with_edit_mode(Box::new(Emacs::new(keybindings)));
        if let Some(history) = history {
            editor = editor.with_history(history);
        }

        Self { editor, candidates }
    }

    /// Point completion at this level's words and read one line.
    fn read(&mut self, prompt: &LevelPrompt, words: &[&str]) -> Line {
        self.candidates.set(words.iter().copied());
        match self.editor.read_line(prompt) {
            Ok(Signal::Success(buffer)) => Line::Text(buffer),
            Ok(Signal::CtrlC(_)) => Line::Interrupted,
            Ok(Signal::CtrlD) => Line::Eof,
            Ok(_) => Line::Interrupted,
            Err(_) => Line::Eof,
        }
    }
}

fn history_path() -> Option<std::path::PathBuf> {
    let dir = config::default_data_dir();
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("history.txt"))
}

/// Whitespace split (`shlex.split`, simplified).
fn tokens(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn is_exit(verb: &str) -> bool {
    verb == "exit"
}

fn is_help(verb: &str) -> bool {
    verb == "help" || verb == "h"
}

/// `output <table|json|slack>` — switches the render format for the rest of
/// the session (available at every level, like `help`/`exit`). `true` if
/// `verb` was `output` (handled either way — success or a usage error).
fn handle_output_command(verb: &str, fmt_arg: Option<&str>) -> bool {
    if verb != "output" {
        return false;
    }
    match fmt_arg {
        Some("table") => {
            view::set_format(view::OutputFormat::Table);
            view::confirm("Output format: table");
        }
        Some("json") => {
            view::set_format(view::OutputFormat::Json);
            view::confirm("Output format: json");
        }
        Some("slack") => {
            view::set_format(view::OutputFormat::Slack);
            view::confirm("Output format: slack (plain ASCII borders, paste into a code block)");
        }
        _ => view::error("usage: output <table|json|slack>"),
    }
    true
}

/// Same as [`handle_output_command`], but for a level whose whole input line
/// is a query/IP (`search`/`whois`) rather than `shlex`-tokenized verbs.
fn try_handle_output_line(line: &str) -> bool {
    let args = tokens(line);
    let Some(verb) = args.first().map(String::as_str) else {
        return false;
    };
    handle_output_command(verb, args.get(1).map(String::as_str))
}

/// `save <path>` — writes the last command's result (in whatever format
/// `output` currently has active) to `path`. Available at every level, like
/// `output`/`help`/`exit`. `true` if `verb` was `save` (handled either way).
fn handle_save_command(verb: &str, path_arg: Option<&str>) -> bool {
    if verb != "save" {
        return false;
    }
    match path_arg {
        Some(path) => match view::save_last(std::path::Path::new(path)) {
            Ok(resolved) => view::confirm(&format!("Saved to {}", resolved.display())),
            Err(err) => view::error(&err),
        },
        None => view::error("usage: save <path>"),
    }
    true
}

/// Same as [`handle_save_command`], but for a level whose whole input line is
/// a query/IP (`search`/`whois`) rather than `shlex`-tokenized verbs.
fn try_handle_save_line(line: &str) -> bool {
    let args = tokens(line);
    let Some(verb) = args.first().map(String::as_str) else {
        return false;
    };
    handle_save_command(verb, args.get(1).map(String::as_str))
}

/// Run `args` against the first matching command. `false` if no command owns
/// the verb (caller prints its level's "not found" message).
/// Shown (and animated) on stderr for as long as `fut` is pending, then
/// cleared — so a slow API call looks like it's working rather than a frozen
/// prompt. Cleared the same way either way (success or error), since the
/// caller still has to print its own result/error afterwards.
async fn with_spinner<F: std::future::Future>(label: &str, fut: F) -> F::Output {
    use std::io::Write;
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    tokio::pin!(fut);
    let mut ticks = tokio::time::interval(std::time::Duration::from_millis(80));
    let mut frame = 0usize;
    loop {
        tokio::select! {
            biased;
            result = &mut fut => {
                eprint!("\r\x1b[K");
                let _ = std::io::stderr().flush();
                return result;
            }
            _ = ticks.tick() => {
                eprint!("\r{} {label}", FRAMES[frame % FRAMES.len()]);
                let _ = std::io::stderr().flush();
                frame += 1;
            }
        }
    }
}

/// `-w` / `--watch` / `--watch=<secs>` as the trailing argument → the
/// interval in seconds (default 15), with that argument stripped from the
/// returned args. Not a live Kubernetes watch stream — a polling refresh,
/// the same idea as the Unix `watch` command wrapped around `kubectl get`.
fn extract_watch_flag(args: &[String]) -> (Vec<String>, Option<u64>) {
    let Some(last) = args.last() else {
        return (args.to_vec(), None);
    };
    let interval = match last.as_str() {
        "-w" | "--watch" => Some(15),
        other => other
            .strip_prefix("--watch=")
            .or_else(|| other.strip_prefix("-w="))
            .and_then(|secs| secs.parse().ok()),
    };
    let mut args = args.to_vec();
    if interval.is_some() {
        args.pop();
    }
    (args, interval)
}

/// Run `cmd` once against `args`, showing a spinner while it's in flight.
async fn run_once(cmd: &dyn Command, cluster: &ClusterClient, args: &[String]) {
    match with_spinner("Fetching...", cmd.run(cluster, args)).await {
        Ok(output) => view::render(&output),
        Err(err) => view::error(&format!("{err:#}")),
    }
}

/// Re-runs `cmd` every `interval_secs`, clearing the screen each time, until
/// Ctrl-C. Lets `pods -w` (or any `dispatch`-driven command/view) replace
/// manually re-typing the same command to watch a rollout progress.
async fn run_watch(
    cmd: &dyn Command,
    cluster: &ClusterClient,
    args: &[String],
    interval_secs: u64,
) {
    let interval = std::time::Duration::from_secs(interval_secs);
    loop {
        print!("\x1b[2J\x1b[H"); // clear screen, cursor to top-left
        println!(
            "Every {interval_secs}s: {}    {}",
            args.join(" "),
            k8s_openapi::jiff::Timestamp::now()
        );
        println!();
        run_once(cmd, cluster, args).await;
        println!("\n(Ctrl-C to stop watching)");
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => break,
        }
    }
}

async fn dispatch(cmds: &[Box<dyn Command>], cluster: &ClusterClient, args: &[String]) -> bool {
    let Some(verb) = args.first() else {
        return true;
    };
    let Some(cmd) = cmds.iter().find(|c| c.name() == verb) else {
        return false;
    };
    let (args, watch_interval) = extract_watch_flag(args);
    match watch_interval {
        Some(secs) => run_watch(cmd.as_ref(), cluster, &args, secs).await,
        None => run_once(cmd.as_ref(), cluster, &args).await,
    }
    true
}

fn help_entries(cmds: &[Box<dyn Command>]) -> Vec<(&'static str, &'static str)> {
    cmds.iter().map(|c| (c.name(), c.help())).collect()
}

fn verbs(cmds: &[Box<dyn Command>]) -> Vec<&'static str> {
    cmds.iter().map(|c| c.name()).collect()
}

/// Entry point — L0.
pub async fn run(registry: ClusterRegistry) -> Result<()> {
    let mut sess = Session::new();
    view::note("Welcome to Devops Center !");
    view::note(
        "Tip: append -w or --watch=<secs> to any command (e.g. `pods -w`) to poll it \
         every 15s — Ctrl-C to stop.",
    );
    let prompt =
        LevelPrompt::with_toolbar("devops_center", &["kube", "output", "save", "help", "exit"]);

    loop {
        match sess.read(&prompt, &["kube", "output", "save", "help", "exit"]) {
            Line::Text(line) => {
                let args = tokens(&line);
                let Some(verb) = args.first().map(String::as_str) else {
                    continue;
                };
                if is_exit(verb) {
                    break;
                }
                if is_help(verb) {
                    view::render_help("Commands", &[("kube", "Interact with the cluster")]);
                    continue;
                }
                if handle_output_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if handle_save_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if verb == "kube" {
                    context_picker(&mut sess, &registry).await?;
                }
            }
            Line::Interrupted => continue,
            Line::Eof => {
                view::note("See You!!!!");
                break;
            }
        }
    }
    Ok(())
}

/// L1 — pick a context.
async fn context_picker(sess: &mut Session, registry: &ClusterRegistry) -> Result<()> {
    let names = registry.context_names();
    show_contexts(&names);
    let prompt = LevelPrompt::new("kube");
    let mut words: Vec<&str> = names.iter().map(String::as_str).collect();
    words.extend(["output", "save", "help", "exit"]);

    loop {
        match sess.read(&prompt, &words) {
            Line::Text(line) => {
                let choice = line.trim();
                if choice.is_empty() {
                    continue;
                }
                if is_exit(choice) {
                    break;
                }
                if is_help(choice) {
                    show_contexts(&names);
                    continue;
                }
                if try_handle_output_line(choice) {
                    continue;
                }
                if try_handle_save_line(choice) {
                    continue;
                }
                match registry.get(choice) {
                    Some(cluster) => context_menu(sess, cluster).await?,
                    None => { /* Python silently ignores unknown contexts */ }
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

fn show_contexts(names: &[String]) {
    view::render(&Output::table(
        ["Contexts"],
        names.iter().map(|n| [n.clone()]),
    ));
}

/// L2 — a chosen context.
async fn context_menu(sess: &mut Session, cluster: &ClusterClient) -> Result<()> {
    let label = format!("({}):context", cluster.context());
    let prompt = LevelPrompt::with_toolbar(label, &["ns", "search", "whois", "warnings", "views"]);
    let words = [
        "ns", "search", "whois", "warnings", "views", "output", "save", "help", "exit",
    ];

    loop {
        match sess.read(&prompt, &words) {
            Line::Text(line) => {
                let args = tokens(&line);
                let Some(verb) = args.first().map(String::as_str) else {
                    continue;
                };
                if is_exit(verb) {
                    break;
                }
                if is_help(verb) {
                    view::render_help(
                        "Commands",
                        &[
                            ("ns", "Interact with namespaces"),
                            ("search", "Look for a microservice into the namespaces"),
                            ("whois", "Find the pod/service for a given IP"),
                            ("warnings", "Every Warning event across all namespaces"),
                            ("views", "Shows distinct views"),
                        ],
                    );
                    continue;
                }
                if handle_output_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if handle_save_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                match verb {
                    "ns" => namespaces_menu(sess, cluster).await?,
                    "search" => search_menu(sess, cluster).await?,
                    "whois" => whois_menu(sess, cluster).await?,
                    "warnings" => {
                        match with_spinner("Fetching...", Warnings.run(cluster, &args)).await {
                            Ok(output) => view::render(&output),
                            Err(err) => view::error(&format!("{err:#}")),
                        }
                    }
                    "views" => views_menu(sess, cluster).await?,
                    _ => view::error("Command not found!!!"),
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

/// L3 — namespaces. `list` / `create` / `delete`, or a namespace name to enter.
async fn namespaces_menu(sess: &mut Session, cluster: &ClusterClient) -> Result<()> {
    let cmds: Vec<Box<dyn Command>> = vec![
        Box::new(NamespacesList),
        Box::new(NamespaceCreate),
        Box::new(NamespaceDelete),
    ];
    let label = format!("({}):namespaces", cluster.context());
    let prompt = LevelPrompt::with_toolbar(label, &["list", "create", "delete"]);

    // Live completion: verbs + current namespace names.
    let mut ns_names = namespace_names(cluster).await.unwrap_or_default();

    loop {
        let mut words: Vec<&str> = verbs(&cmds);
        words.extend(["output", "save", "help", "exit"]);
        words.extend(ns_names.iter().map(String::as_str));

        match sess.read(&prompt, &words) {
            Line::Text(line) => {
                let args = tokens(&line);
                let Some(verb) = args.first().map(String::as_str) else {
                    continue;
                };
                if is_exit(verb) {
                    break;
                }
                if is_help(verb) {
                    view::render_help("Commands", &help_entries(&cmds));
                    continue;
                }
                if handle_output_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if handle_save_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if dispatch(&cmds, cluster, &args).await {
                    ns_names = namespace_names(cluster).await.unwrap_or(ns_names);
                    continue;
                }
                if ns_names.iter().any(|n| n == verb) {
                    namespace_ops_menu(sess, cluster, verb).await?;
                } else {
                    view::error("Command not found!!!");
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

/// L4 — operations inside one namespace.
async fn namespace_ops_menu(
    sess: &mut Session,
    cluster: &ClusterClient,
    namespace: &str,
) -> Result<()> {
    let ns = namespace.to_string();
    let cmds: Vec<Box<dyn Command>> = vec![
        Box::new(PodsList {
            namespace: ns.clone(),
        }),
        Box::new(PodLogs {
            namespace: ns.clone(),
        }),
        Box::new(PodLabels {
            namespace: ns.clone(),
        }),
        Box::new(PodExec {
            namespace: ns.clone(),
        }),
        Box::new(PodDelete {
            namespace: ns.clone(),
        }),
        Box::new(PodDescribe {
            namespace: ns.clone(),
        }),
        Box::new(NamespaceEvents {
            namespace: ns.clone(),
        }),
        Box::new(ServiceEndpoints {
            namespace: ns.clone(),
        }),
        Box::new(ConfigCheck {
            namespace: ns.clone(),
        }),
        Box::new(ConfigMapShow {
            namespace: ns.clone(),
        }),
        Box::new(SecretShow {
            namespace: ns.clone(),
        }),
        Box::new(ImageCheck {
            namespace: ns.clone(),
        }),
        Box::new(CanI {
            namespace: ns.clone(),
        }),
        Box::new(IstioSidecarCheck {
            namespace: ns.clone(),
        }),
        Box::new(RolloutStatus {
            namespace: ns.clone(),
        }),
        Box::new(NamespaceSummary { namespace: ns }),
    ];
    let label = format!("({}):{}", cluster.context(), namespace);
    let prompt = LevelPrompt::with_toolbar(
        label,
        &[
            "pods",
            "logs",
            "labels",
            "exec",
            "delete",
            "describe",
            "events",
            "endpoints",
            "configcheck",
            "configmap",
            "secret",
            "imagecheck",
            "can-i",
            "istio-sidecar",
            "rollout",
            "summary",
        ],
    );
    let mut words: Vec<&str> = verbs(&cmds);
    words.extend(["output", "save", "help", "exit"]);

    loop {
        match sess.read(&prompt, &words) {
            Line::Text(line) => {
                let args = tokens(&line);
                let Some(verb) = args.first().map(String::as_str) else {
                    continue;
                };
                if is_exit(verb) {
                    break;
                }
                if is_help(verb) {
                    view::render_help("Commands", &help_entries(&cmds));
                    continue;
                }
                if handle_output_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if handle_save_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if !dispatch(&cmds, cluster, &args).await {
                    view::error("Command not found!!!");
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

/// L3-search — every input line is a query.
async fn search_menu(sess: &mut Session, cluster: &ClusterClient) -> Result<()> {
    let search = PodSearch;
    let label = format!("({})search", cluster.context());
    let prompt = LevelPrompt::new(label);

    loop {
        match sess.read(&prompt, &["output", "save", "help", "exit"]) {
            Line::Text(line) => {
                let query = line.trim();
                if query.is_empty() {
                    continue;
                }
                if is_exit(query) {
                    break;
                }
                if is_help(query) {
                    view::note("You have to add the microservice to search");
                    continue;
                }
                if try_handle_output_line(query) {
                    continue;
                }
                if try_handle_save_line(query) {
                    continue;
                }
                let args = vec!["search".to_string(), query.to_string()];
                match with_spinner("Searching...", search.run(cluster, &args)).await {
                    Ok(output) => view::render(&output),
                    Err(err) => view::error(&format!("{err:#}")),
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

/// L3-whois — every input line is an IP to look up.
async fn whois_menu(sess: &mut Session, cluster: &ClusterClient) -> Result<()> {
    let whois = WhoIs;
    let label = format!("({})whois", cluster.context());
    let prompt = LevelPrompt::new(label);

    loop {
        match sess.read(&prompt, &["output", "save", "help", "exit"]) {
            Line::Text(line) => {
                let query = line.trim();
                if query.is_empty() {
                    continue;
                }
                if is_exit(query) {
                    break;
                }
                if is_help(query) {
                    view::note("You have to add the IP to look up");
                    continue;
                }
                if try_handle_output_line(query) {
                    continue;
                }
                if try_handle_save_line(query) {
                    continue;
                }
                let args = vec!["whois".to_string(), query.to_string()];
                match with_spinner("Looking up...", whois.run(cluster, &args)).await {
                    Ok(output) => view::render(&output),
                    Err(err) => view::error(&format!("{err:#}")),
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

/// L3-views — dispatch a verb over the read-only reports.
async fn views_menu(sess: &mut Session, cluster: &ClusterClient) -> Result<()> {
    let cmds: Vec<Box<dyn Command>> = vec![
        Box::new(DeployView),
        Box::new(StatefulsetView),
        Box::new(DaemonSetView),
        Box::new(JobView),
        Box::new(CronJobView),
        Box::new(HpaView),
        Box::new(PdbView),
        Box::new(PvcView),
        Box::new(PodResourcesView),
        Box::new(UsageView),
        Box::new(IngressView),
        Box::new(NodesView),
        Box::new(NodeDescribe),
        Box::new(TaintsView),
        Box::new(IstioVirtualServicesView),
        Box::new(IstioDestinationRulesView),
        Box::new(IstioGatewaysView),
        Box::new(IstioPeerAuthView),
        Box::new(IstioAuthzView),
        Box::new(CanaryView),
    ];
    let label = format!("({}):views", cluster.context());
    let toolbar: Vec<&str> = verbs(&cmds);
    let prompt = LevelPrompt::with_toolbar(label, &toolbar);
    let mut words: Vec<&str> = verbs(&cmds);
    words.extend(["output", "save", "help", "exit"]);

    loop {
        match sess.read(&prompt, &words) {
            Line::Text(line) => {
                let args = tokens(&line);
                let Some(verb) = args.first().map(String::as_str) else {
                    continue;
                };
                if is_exit(verb) {
                    break;
                }
                if is_help(verb) {
                    view::render_help("Views", &help_entries(&cmds));
                    continue;
                }
                if handle_output_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if handle_save_command(verb, args.get(1).map(String::as_str)) {
                    continue;
                }
                if !dispatch(&cmds, cluster, &args).await {
                    view::error("View not found!!!");
                }
            }
            Line::Interrupted => continue,
            Line::Eof => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_splits_on_any_whitespace_and_trims() {
        assert_eq!(tokens("  logs   0.1  "), vec!["logs", "0.1"]);
        assert!(tokens("   ").is_empty());
    }

    #[test]
    fn extract_watch_flag_recognises_bare_and_long_forms_with_default_interval() {
        let (args, interval) = extract_watch_flag(&["pods".into(), "-w".into()]);
        assert_eq!(args, vec!["pods".to_string()]);
        assert_eq!(interval, Some(15));

        let (args, interval) = extract_watch_flag(&["pods".into(), "--watch".into()]);
        assert_eq!(args, vec!["pods".to_string()]);
        assert_eq!(interval, Some(15));
    }

    #[test]
    fn extract_watch_flag_recognises_a_custom_interval() {
        let (args, interval) =
            extract_watch_flag(&["pods".into(), "web".into(), "--watch=5".into()]);
        assert_eq!(args, vec!["pods".to_string(), "web".to_string()]);
        assert_eq!(interval, Some(5));
    }

    #[test]
    fn extract_watch_flag_leaves_args_untouched_when_absent_or_unparseable() {
        let (args, interval) = extract_watch_flag(&["pods".into(), "web".into()]);
        assert_eq!(args, vec!["pods".to_string(), "web".to_string()]);
        assert_eq!(interval, None);

        let (args, interval) = extract_watch_flag(&["pods".into(), "--watch=soon".into()]);
        assert_eq!(args, vec!["pods".to_string(), "--watch=soon".to_string()]);
        assert_eq!(interval, None);

        let (args, interval) = extract_watch_flag(&[]);
        assert!(args.is_empty());
        assert_eq!(interval, None);
    }

    #[test]
    fn exit_and_help_verbs() {
        assert!(is_exit("exit"));
        assert!(!is_exit("quit"));
        assert!(is_help("help"));
        assert!(is_help("h"));
        assert!(!is_help("help-me"));
    }

    #[test]
    fn handle_output_command_ignores_other_verbs() {
        assert!(!handle_output_command("pods", Some("slack")));
    }

    #[test]
    fn handle_output_command_recognises_every_format_and_rejects_garbage() {
        assert!(handle_output_command("output", Some("table")));
        assert!(handle_output_command("output", Some("json")));
        assert!(handle_output_command("output", Some("slack")));
        // Still "handled" (it's the `output` verb), just with a usage error.
        assert!(handle_output_command("output", Some("yaml")));
        assert!(handle_output_command("output", None));
    }

    #[test]
    fn try_handle_output_line_parses_the_whole_line() {
        assert!(try_handle_output_line("output slack"));
        assert!(!try_handle_output_line("my-service"));
        assert!(!try_handle_output_line(""));
    }

    #[test]
    fn handle_save_command_ignores_other_verbs() {
        assert!(!handle_save_command("pods", Some("out.json")));
    }

    #[test]
    fn handle_save_command_recognises_save_with_or_without_a_path() {
        // "Handled" either way: with a path it attempts the save (and may
        // report "nothing to save yet" via view::error — no file is
        // written), without one it's a usage error. Neither writes to disk.
        assert!(handle_save_command("save", Some("out.json")));
        assert!(handle_save_command("save", None));
    }

    #[test]
    fn try_handle_save_line_parses_the_whole_line() {
        assert!(try_handle_save_line("save out.json"));
        assert!(!try_handle_save_line("my-service"));
        assert!(!try_handle_save_line(""));
    }
}
