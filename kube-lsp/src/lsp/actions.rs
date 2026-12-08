//! Code actions and the commands they run: apply, diff, describe, logs,
//! scale, rollouts, port-forwards, Secret conversion and kustomize builds.

use super::*;

/// A code action on the resource under the cursor.
pub(super) struct Action {
    command: &'static str,
    icon: &'static str,
    title: &'static str,
    /// Kinds it applies to; empty = all.
    kinds: &'static [&'static str],
    /// Needs `metadata.name` (it addresses the live object).
    named: bool,
}

pub(super) const ROLLOUT_KINDS: &[&str] = &["Deployment", "StatefulSet", "DaemonSet"];
pub(super) const SCALE_KINDS: &[&str] = &["Deployment", "StatefulSet", "ReplicaSet"];
pub(super) const FORWARD_KINDS: &[&str] = &["Pod", "Service", "Deployment", "StatefulSet", "ReplicaSet", "DaemonSet"];

pub(super) const ACTIONS: &[Action] = &[
    Action { command: "kube.apply", icon: "🚀", title: "Apply", kinds: &[], named: false },
    Action { command: "kube.diff", icon: "🔍", title: "Diff with cluster", kinds: &[], named: false },
    Action { command: "kube.dryRun", icon: "🧪", title: "Dry-run on server", kinds: &[], named: false },
    Action { command: "kube.describe", icon: "📋", title: "Describe", kinds: &[], named: false },
    Action { command: "kube.getLive", icon: "📄", title: "Open live YAML", kinds: &[], named: false },
    Action { command: "kube.logs", icon: "📜", title: "Show logs", kinds: WORKLOADS, named: true },
    Action { command: "kube.portForward", icon: "🔌", title: "Port-forward…", kinds: FORWARD_KINDS, named: true },
    Action { command: "kube.scale", icon: "⚖️", title: "Scale…", kinds: SCALE_KINDS, named: true },
    Action { command: "kube.restart", icon: "🔄", title: "Restart", kinds: ROLLOUT_KINDS, named: true },
    Action { command: "kube.undo", icon: "⏪", title: "Undo last rollout", kinds: ROLLOUT_KINDS, named: true },
    Action { command: "kube.delete", icon: "🗑️", title: "Delete from cluster", kinds: &[], named: false },
];

/// Commands that edit the buffer or choose which cluster everything talks to.
pub(super) const OTHER_COMMANDS: &[&str] = &[
    "kube.useKubeconfig",
    "kube.switchContext",
    "kube.installTasks",
    "kube.stopForward",
    "kube.decodeSecret",
    "kube.encodeSecret",
    "kube.kustomizeBuild",
    "kube.kustomizeDryRun",
    "kube.kustomizeDiff",
    "kube.kustomizeApply",
    "kube.kustomizeDelete",
];

pub(super) const WORKLOADS: &[&str] = &["Pod", "Deployment", "StatefulSet", "DaemonSet", "ReplicaSet", "Job"];

impl Server {
    // -- code actions & commands --------------------------------------------

    pub(super) fn code_actions(&self, p: &Value) -> Value {
        let Some((uri, text)) = self.text(p) else { return json!([]) };
        let line = p["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
        let lines = yaml::lines(&text);
        let docs = yaml::parse(&lines);
        let Some((index, doc)) = yaml::doc_at(&docs, line) else { return json!([]) };
        if uri_to_path(&uri).is_some_and(|p| helm::is_chart_file(&p)) {
            return json!([]);
        }
        let kustomization = kustomize::is_kustomization(&uri, doc) && uri_to_path(&uri).is_some();
        let title = |icon: &str, text: &str| format!("{icon} {text}");
        let action = |cmd: &str, title: String, arg: i64| {
            json!({
                "title": title,
                "kind": "source.kubernetes",
                "command": { "title": title, "command": cmd, "arguments": [uri, arg] }
            })
        };
        let mut session_actions = Vec::new();
        if (doc.is_resource() || kustomization) && !doc.is_kubeconfig() {
            session_actions.push(action("kube.switchContext", title("☸️", "Switch cluster context…"), -1));
        }
        match install::task_state() {
            _ if !doc.is_resource() && !kustomization => {}
            TaskState::Current => {}
            TaskState::Missing => {
                session_actions.push(action("kube.installTasks", title("🧩", "Set up command palette tasks"), -1));
            }
            TaskState::Outdated => {
                session_actions.push(action("kube.installTasks", title("🧩", "Update command palette tasks"), -1));
            }
        }
        if doc.is_kubeconfig() {
            session_actions.insert(0, action("kube.useKubeconfig", title("🔗", "Connect using this kubeconfig"), -1));
            return Value::Array(session_actions);
        }
        let mut actions = Vec::new();
        if kustomization {
            actions.push(action("kube.kustomizeBuild", title("🧱", "Preview build"), -1));
            actions.push(action("kube.kustomizeApply", title("🚀", "Apply"), -1));
            actions.push(action("kube.kustomizeDiff", title("🔍", "Diff with cluster"), -1));
            actions.push(action("kube.kustomizeDryRun", title("🧪", "Dry-run on server"), -1));
            actions.push(action("kube.kustomizeDelete", title("🗑️", "Delete from cluster"), -1));
            actions.extend(session_actions);
            return Value::Array(actions);
        }
        if let (Some(api), Some(line)) = (doc.api_version.as_deref(), api_version_line(&lines, doc)) {
            if let Some((_, Some(new))) = lint::removed_api(api, doc.kind.as_deref().unwrap_or_default()) {
                let (start, end) = yaml::value_range(lines[line]).unwrap_or((0, 0));
                let text = lines[line];
                let fix = title("🛠️", &format!("Change apiVersion to {new}"));
                actions.push(json!({
                    "title": fix,
                    "kind": "quickfix",
                    "edit": { "changes": { uri.clone(): [{
                        "range": {
                            "start": { "line": line, "character": utf16_len(&text[..start]) },
                            "end": { "line": line, "character": utf16_len(&text[..end]) }
                        },
                        "newText": new
                    }] } }
                }));
            }
        }
        // Buffer edits work on any Secret, even one that isn't complete yet.
        if secret::can_convert(&lines, doc, secret::Direction::Decode) {
            actions.push(action("kube.decodeSecret", title("🔓", "Decode data into stringData"), index as i64));
        }
        if secret::can_convert(&lines, doc, secret::Direction::Encode) {
            actions.push(action("kube.encodeSecret", title("🔒", "Encode stringData into data"), index as i64));
        }
        if !doc.is_cluster_object(&lines) {
            actions.extend(session_actions);
            return Value::Array(actions);
        }
        let label = doc.label();
        let kind = doc.kind.as_deref().unwrap_or_default();
        let fits = |a: &&Action| (a.kinds.is_empty() || a.kinds.contains(&kind)) && (doc.name.is_some() || !a.named);
        actions.extend(
            ACTIONS.iter().filter(fits).map(|a| action(a.command, title(a.icon, a.title), index as i64)),
        );
        // Delete (always last, always offered) stays last; running forwards
        // of this resource can be stopped from just above it.
        let delete_action = actions.pop();
        for f in self.forwards.active().iter().filter(|f| f.label == label && f.namespace == doc.namespace) {
            let text = format!("Stop port-forward {}", f.describe());
            actions.push(action("kube.stopForward", title("⏹️", &text), f.id as i64));
        }
        actions.extend(delete_action);
        let count = docs.iter().filter(|d| d.is_cluster_object(&lines)).count();
        if count > 1 {
            actions.push(action("kube.apply", title("🚀", &format!("Apply all {count} resources in file")), -1));
            actions.push(action("kube.diff", title("🔍", &format!("Diff all {count} resources in file")), -1));
        }
        actions.extend(session_actions);
        Value::Array(actions)
    }

    pub(super) fn execute(&mut self, p: &Value) {
        let command = p["command"].as_str().unwrap_or_default().to_string();
        let args = p["arguments"].as_array().cloned().unwrap_or_default();
        let uri = args.first().and_then(Value::as_str).unwrap_or_default();
        let index = args.get(1).and_then(Value::as_i64).unwrap_or(-1);
        match command.as_str() {
            "kube.switchContext" => return self.prompt_context(None),
            "kube.installTasks" => {
                return match install::write_snippet() {
                    Ok(path) => {
                        self.client.open_document(&path);
                        self.client.show(
                            3,
                            "Kubernetes: copy these tasks into your tasks file (\"zed: open tasks\"), \
                             then find them with \"task: spawn\".",
                        );
                    }
                    Err(e) => self.client.show(1, format!("Kubernetes: {e}")),
                };
            }
            _ => {}
        }
        if command == "kube.stopForward" {
            return match self.forwards.stop(index as u64) {
                Some(f) => self.client.show(3, format!("Kubernetes: stopped port-forward {} ({})", f.label, f.describe())),
                None => self.client.show(2, "Kubernetes: that port-forward has already stopped"),
            };
        }
        let Some(text) = self.documents.get(uri).cloned() else {
            return self.client.show(1, "Kubernetes: document is not open");
        };
        if command == "kube.useKubeconfig" {
            return self.use_kubeconfig(uri, &text);
        }
        if let Some(verb) = command.strip_prefix("kube.kustomize") {
            return self.kustomize(verb, uri, &text);
        }
        let lines = yaml::lines(&text);
        let docs = yaml::parse(&lines);
        let selected: Vec<&Doc> = if index < 0 {
            docs.iter().filter(|d| d.is_cluster_object(&lines)).collect()
        } else {
            match docs.get(index as usize) {
                Some(d) => vec![d],
                None => return self.client.show(1, "Kubernetes: resource no longer exists in file"),
            }
        };
        let batches = manifest::batches(self.kubectl.default_namespace().as_deref(), &lines, &selected);
        let doc = (index >= 0).then(|| selected[0].clone());
        let label = doc.as_ref().map(Doc::label).unwrap_or_else(|| "all resources".into());

        if let ("kube.decodeSecret" | "kube.encodeSecret", Some(doc)) = (command.as_str(), &doc) {
            let direction =
                if command == "kube.decodeSecret" { secret::Direction::Decode } else { secret::Direction::Encode };
            return match secret::convert(&lines, doc, direction) {
                Ok(edits) => {
                    let edits: Vec<Value> = edits.iter().map(|e| line_edit(&lines, e)).collect();
                    self.client.request("workspace/applyEdit", json!({
                        "label": "Convert Secret",
                        "edit": { "changes": { uri: edits } }
                    }));
                }
                Err(e) => self.client.show(1, format!("Kubernetes: {e}")),
            };
        }
        let needs_target = matches!(command.as_str(), "kube.restart" | "kube.undo" | "kube.scale" | "kube.portForward");
        if needs_target {
            let (target, namespace) = match doc.as_ref().ok_or_else(|| "this action needs a single resource".to_string()).and_then(object_target) {
                Ok(t) => t,
                Err(e) => return self.client.show(1, format!("Kubernetes: {e}")),
            };
            let ctx = self.kubectl.current_context();
            match command.as_str() {
                "kube.restart" => {
                    let warning = format!("Restart {label} in '{ctx}'? Its pods are replaced one by one.");
                    let mut args = vec!["rollout".to_string(), "restart".into(), target];
                    args.extend(namespace);
                    let id = self.client.request(
                        "window/showMessageRequest",
                        json!({ "type": 2, "message": warning, "actions": [{ "title": "Restart" }, { "title": "Cancel" }] }),
                    );
                    self.pending.insert(id, Pending::Confirm { button: "Restart".into(), args, label });
                }
                "kube.undo" => self.prompt_undo(target, namespace, label),
                "kube.scale" => self.prompt_scale(target, namespace, label),
                _ => {
                    let doc = doc.expect("checked above");
                    self.prompt_ports(uri, &text, &doc, target, label);
                }
            }
            return;
        }

        if command == "kube.delete" {
            let ctx = self.kubectl.current_context();
            let id = self.client.request(
                "window/showMessageRequest",
                json!({
                    "type": 2,
                    "message": format!("Delete {label} from cluster context '{ctx}'?"),
                    "actions": [{ "title": "Delete" }, { "title": "Cancel" }]
                }),
            );
            if let Some(batch) = batches.into_iter().next() {
                self.pending.insert(id, Pending::Delete { batch, label });
            }
            return;
        }

        let (client, kubectl, live) = (self.client.clone(), self.kubectl.clone(), self.live.clone());
        std::thread::spawn(move || {
            run_command(&client, &kubectl, &command, &batches, doc.as_ref(), &label);
            if command == "kube.apply" {
                live.nudge();
            }
        });
    }

    // -- kustomize -------------------------------------------------------------

    /// Builds the kustomization and previews, dry-runs, diffs, applies or
    /// deletes the result. kustomize reads files from disk, so unsaved edits
    /// in its folders must be saved first.
    pub(super) fn kustomize(&mut self, verb: &str, uri: &str, text: &str) {
        let Some(dir) = uri_to_path(uri).and_then(|p| p.parent().map(std::path::Path::to_path_buf)) else {
            return self.client.show(1, "Kubernetes: save the kustomization to a file first");
        };
        let lines = yaml::lines(text);
        let docs = yaml::parse(&lines);
        let root = docs.iter().find(|d| kustomize::is_kustomization(uri, d)).and_then(|d| tree::parse(&lines, d));
        let helm = root.as_ref().is_some_and(kustomize::uses_helm);
        let dirs = root.as_ref().map_or_else(|| dir.canonicalize().into_iter().collect(), |r| kustomize::local_dirs(&dir, r));
        let normalize = |t: &str| t.replace("\r\n", "\n");
        let mut unsaved: Vec<String> = self
            .documents
            .iter()
            .filter_map(|(u, t)| {
                let path = uri_to_path(u)?.canonicalize().ok()?;
                let disk = std::fs::read_to_string(&path).ok()?;
                (dirs.iter().any(|d| path.starts_with(d)) && normalize(&disk) != normalize(t))
                    .then(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .flatten()
            })
            .collect();
        if !unsaved.is_empty() {
            unsaved.sort();
            let files = unsaved.join(", ");
            return self.client.show(2, format!("Kubernetes: save {files} first; kustomize reads the files from disk"));
        }
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let label = format!("kustomization {name}");
        if verb == "Delete" {
            let ctx = self.kubectl.current_context();
            let id = self.client.request(
                "window/showMessageRequest",
                json!({
                    "type": 2,
                    "message": format!("Delete everything {label} builds from cluster context '{ctx}'?"),
                    "actions": [{ "title": "Delete" }, { "title": "Cancel" }]
                }),
            );
            self.pending.insert(id, Pending::DeleteKustomization { dir, helm, label });
            return;
        }
        let command = match verb {
            "Build" => "build",
            "DryRun" => "kube.dryRun",
            "Diff" => "kube.diff",
            "Apply" => "kube.apply",
            other => return self.client.show(1, format!("unknown command kube.kustomize{other}")),
        };
        let (client, kubectl, live) = (self.client.clone(), self.kubectl.clone(), self.live.clone());
        std::thread::spawn(move || {
            let ctx = kubectl.current_context();
            let built = match kustomize::build(&kubectl, &dir, helm) {
                Ok(b) => b,
                Err(e) => return client.show(1, format!("Kubernetes: kustomize build of {name} failed: {e}")),
            };
            if command == "build" {
                return match write_output("build", &name, "yaml", &built) {
                    Ok(path) => client.open_document(&path),
                    Err(e) => client.show(1, format!("could not write build output: {e}")),
                };
            }
            let lines = yaml::lines(&built);
            let docs = yaml::parse(&lines);
            let objects: Vec<&Doc> = docs.iter().filter(|d| d.is_cluster_object(&lines)).collect();
            if objects.is_empty() {
                return client.show(2, format!("[{ctx}] {label} builds no objects"));
            }
            let batches = manifest::batches(kubectl.default_namespace().as_deref(), &lines, &objects);
            run_command(&client, &kubectl, command, &batches, None, &label);
            if command == "kube.apply" {
                live.nudge();
            }
        });
    }

    // -- scale and port-forward ---------------------------------------------

    /// Asks for a replica count, offering numbers around the current one.
    pub(super) fn prompt_scale(&mut self, target: String, namespace: Vec<String>, label: String) {
        let id = self.client.next_request_id();
        let (client, kubectl) = (self.client.clone(), self.kubectl.clone());
        let mut args = vec!["get".to_string(), target.clone(), "-o".into(), "jsonpath={.spec.replicas}".into()];
        args.extend(namespace.iter().cloned());
        self.pending.insert(id.clone(), Pending::Scale { target, namespace, label: label.clone() });
        std::thread::spawn(move || {
            let current = match kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
                Ok(out) => out.trim().parse::<u32>().unwrap_or(1),
                Err(e) => return client.show(1, format!("Kubernetes: could not read {label}: {e}")),
            };
            let mut counts: Vec<u32> = vec![0, 1, 2, 3, 5, 10, current.saturating_sub(1), current + 1, current * 2];
            counts.retain(|c| *c != current);
            counts.sort_unstable();
            counts.dedup();
            let mut actions: Vec<Value> = counts.iter().map(|c| json!({ "title": c.to_string() })).collect();
            actions.push(json!({ "title": "Cancel" }));
            client.request_with(
                id,
                "window/showMessageRequest",
                json!({
                    "type": 3,
                    "message": format!("Scale {label} in '{}' (now {current} replicas) to:", kubectl.current_context()),
                    "actions": actions
                }),
            );
        });
    }

    /// Asks before rolling back, showing the revision it goes back to.
    pub(super) fn prompt_undo(&mut self, target: String, namespace: Vec<String>, label: String) {
        let id = self.client.next_request_id();
        let (client, kubectl) = (self.client.clone(), self.kubectl.clone());
        let mut args = vec!["rollout".to_string(), "undo".into(), target.clone()];
        args.extend(namespace.iter().cloned());
        self.pending.insert(id.clone(), Pending::Confirm { button: "Undo".into(), args, label: label.clone() });
        std::thread::spawn(move || {
            let mut args = vec!["rollout".to_string(), "history".into(), target.clone()];
            args.extend(namespace.iter().cloned());
            let history = match kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
                Ok(out) => rollout::parse_history(&out),
                Err(e) => return client.show(1, format!("Kubernetes: could not read the rollout history of {label}: {e}")),
            };
            let [.., previous, current] = history.as_slice() else {
                return client.show(2, format!("Kubernetes: {label} has no earlier revision to roll back to"));
            };
            let images = |revision: u64| {
                let mut args = vec![
                    "rollout".to_string(),
                    "history".into(),
                    target.clone(),
                    format!("--revision={revision}"),
                    "-o".into(),
                    "jsonpath={.spec.template.spec.containers[*].image}".into(),
                ];
                args.extend(namespace.iter().cloned());
                kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None).ok()
            };
            let message = rollout::undo_message(
                &label,
                &kubectl.current_context(),
                (previous, images(previous.number)),
                (current, images(current.number)),
            );
            client.request_with(
                id,
                "window/showMessageRequest",
                json!({ "type": 2, "message": message, "actions": [{ "title": "Undo" }, { "title": "Cancel" }] }),
            );
        });
    }

    /// Ports declared in the manifest; asks which to forward when there are several.
    pub(super) fn prompt_ports(&mut self, uri: &str, text: &str, doc: &Doc, target: String, label: String) {
        let lines = yaml::lines(text);
        let one = doc.text(&lines);
        let entry = refs::scan(uri, &one).entries.into_iter().next();
        let ports: Vec<(Option<String>, u16)> = entry
            .map(|e| e.ports.into_iter().filter_map(|(n, p)| Some((n, u16::try_from(p?).ok()?))).collect())
            .unwrap_or_default();
        let namespace = doc.namespace.clone();
        match ports.as_slice() {
            [] => self.client.show(
                2,
                format!("Kubernetes: {label} declares no ports to forward (containerPort, or Service ports)"),
            ),
            [(_, port)] => self.start_forward(target, label, namespace, vec![*port]),
            _ => {
                let mut choices: Vec<(String, Vec<u16>)> = ports
                    .iter()
                    .map(|(n, p)| (n.as_ref().map_or_else(|| p.to_string(), |n| format!("{p} ({n})")), vec![*p]))
                    .collect();
                choices.push(("All ports".into(), ports.iter().map(|(_, p)| *p).collect()));
                let mut actions: Vec<Value> = choices.iter().map(|(c, _)| json!({ "title": c })).collect();
                actions.push(json!({ "title": "Cancel" }));
                let id = self.client.request(
                    "window/showMessageRequest",
                    json!({ "type": 3, "message": format!("Port-forward which port of {label}?"), "actions": actions }),
                );
                self.pending.insert(id, Pending::Ports { target, label, namespace, choices });
            }
        }
    }

    pub(super) fn start_forward(&self, target: String, label: String, namespace: Option<String>, ports: Vec<u16>) {
        let (client, kubectl, forwards) = (self.client.clone(), self.kubectl.clone(), self.forwards.clone());
        std::thread::spawn(move || {
            let ended_client = client.clone();
            let ended = move |info: forward::Info, err: String| {
                let why = if err.is_empty() { String::new() } else { format!(": {}", err.lines().last().unwrap_or_default()) };
                ended_client.show(2, format!("Kubernetes: port-forward {} ({}) stopped{why}", info.label, info.describe()));
            };
            match forwards.start(&kubectl, &target, &label, namespace.as_deref(), &ports, ended) {
                Ok(info) => client.show(
                    3,
                    format!(
                        "[{}] Forwarding {} for {label}. Stop it from the code actions (ctrl-.) on this resource.",
                        info.context,
                        info.describe()
                    ),
                ),
                Err(e) => client.show(1, format!("Kubernetes: port-forward {label} failed: {e}")),
            }
        });
    }

}
pub(super) fn run_command(
    client: &Client,
    kubectl: &Kubectl,
    command: &str,
    batches: &[Batch],
    doc: Option<&Doc>,
    label: &str,
) {
    let ctx = kubectl.current_context();
    // Manifest (`-f -`) commands, with the default namespace where it applies.
    let run_manifest = |base: &[&str]| -> Result<String, String> {
        let mut done = String::new();
        for batch in batches {
            match run_batch(kubectl, base, batch) {
                Ok(out) => done.push_str(&out),
                Err(e) if done.is_empty() => return Err(e),
                Err(e) => return Err(format!("{e} (already done: {})", summarize(&done))),
            }
        }
        Ok(done)
    };
    let report = |res: Result<String, String>, verb: &str| match res {
        Ok(out) => client.show(3, format!("[{ctx}] {}", summarize(&out))),
        Err(e) => client.show(1, format!("[{ctx}] {verb} {label} failed: {e}")),
    };
    let open = |res: Result<String, String>, verb: &str, ext: &str| match res {
        Ok(out) => match write_output(verb, label, ext, &out) {
            Ok(path) => {
                client.open_document(&path);
                client.show(3, format!("[{ctx}] {verb} {label} → {}", path.display()));
            }
            Err(e) => client.show(1, format!("could not write {verb} output: {e}")),
        },
        Err(e) => client.show(1, format!("[{ctx}] {verb} {label} failed: {e}")),
    };
    let target = || doc.ok_or_else(|| "this action needs a single resource".to_string()).and_then(object_target);

    match command {
        "kube.apply" => report(run_manifest(&["apply", "-f", "-"]), "apply"),
        "kube.dryRun" => report(run_manifest(&["apply", "--dry-run=server", "--validate=strict", "-f", "-"]), "dry-run"),
        "kube.diff" => {
            // `kubectl diff` exits 1 when there *are* differences.
            let mut diff = String::new();
            for batch in batches {
                let out = kubectl.exec(&batch_args(&["diff", "-f", "-"], batch), Some(&batch.manifest));
                match out.code {
                    Some(0) => {}
                    Some(1) => diff.push_str(&out.stdout),
                    _ => return open(Err(out.error_text()), "diff", "diff"),
                }
            }
            if diff.is_empty() {
                client.show(3, format!("[{ctx}] {label}: no differences with the cluster"));
            } else {
                open(Ok(diff), "diff", "diff");
            }
        }
        "kube.getLive" => open(run_manifest(&["get", "-f", "-", "-o", "yaml"]), "live", "yaml"),
        "kube.describe" => open(run_manifest(&["describe", "-f", "-"]), "describe", "txt"),
        "kube.logs" => open(
            target().and_then(|(t, ns)| {
                let mut args =
                    vec!["logs".to_string(), t, "--all-containers=true".into(), "--tail=500".into(), "--prefix".into()];
                args.extend(ns);
                kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None)
            }),
            "logs",
            "log",
        ),
        other => client.show(1, format!("unknown command {other}")),
    }
}

/// `kind/name` and the `-n` arguments that address a document's live object.
pub(super) fn object_target(doc: &Doc) -> Result<(String, Vec<String>), String> {
    let kind = safe_arg(doc.kind.as_deref().unwrap_or_default(), "kind")?;
    let name = safe_arg(doc.name.as_deref().ok_or("resource has no metadata.name")?, "name")?;
    let ns = match &doc.namespace {
        Some(ns) => vec!["-n".to_string(), safe_arg(ns, "namespace")?],
        None => Vec::new(),
    };
    let group = doc.api_version.as_deref().and_then(|v| v.split_once('/')).map(|(g, _)| g).unwrap_or_default();
    // `deployment.apps/web` keeps custom resources with common names unambiguous.
    let resource = if group.is_empty() || group.ends_with(".k8s.io") || !group.contains('.') {
        kind.to_lowercase()
    } else {
        format!("{}.{group}", kind.to_lowercase())
    };
    Ok((format!("{resource}/{name}"), ns))
}

/// An LSP edit replacing whole lines.
pub(super) fn line_edit(lines: &[&str], e: &secret::LineEdit) -> Value {
    // At the end of a file without a final newline, end at the last character.
    let end = if e.end < lines.len() {
        json!({ "line": e.end, "character": 0 })
    } else {
        let last = lines.len() - 1;
        json!({ "line": last, "character": utf16_len(lines[last]) })
    };
    let mut text = e.text.clone();
    if e.end >= lines.len() && text.ends_with('\n') {
        text.pop();
    }
    json!({ "range": { "start": { "line": e.start, "character": 0 }, "end": end }, "newText": text })
}

pub(super) fn batch_args<'a>(base: &[&'a str], batch: &'a Batch) -> Vec<&'a str> {
    base.iter().copied().chain(batch.namespace.iter().map(String::as_str)).collect()
}

pub(super) fn run_batch(kubectl: &Kubectl, base: &[&str], batch: &Batch) -> Result<String, String> {
    kubectl.run(&batch_args(base, batch), Some(&batch.manifest))
}

pub(super) fn summarize(out: &str) -> String {
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    match lines.len() {
        0 => "done".into(),
        1..=6 => lines.join("; "),
        n => format!("{}; … ({} more)", lines[..5].join("; "), n - 5),
    }
}

pub(super) fn write_output(verb: &str, label: &str, ext: &str, content: &str) -> std::io::Result<std::path::PathBuf> {
    let safe: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    let path = session::output_dir().join(format!("{verb}-{safe}.{ext}"));
    session::write_private(&path, content.as_bytes())?;
    Ok(path)
}

/// Every command the code actions can run.
pub(super) fn commands() -> Vec<&'static str> {
    ACTIONS.iter().map(|a| a.command).chain(OTHER_COMMANDS.iter().copied()).collect()
}
