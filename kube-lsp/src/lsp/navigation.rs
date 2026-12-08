//! Go to definition, find usages, rename and the outline.

use super::*;

impl Server {
    // -- go to definition ----------------------------------------------------

    /// Jumps from a reference (`configMapRef.name`, `claimName`, `roleRef`,
    /// a label selector, …) to the object in the workspace; for named
    /// references not found locally, opens the live object from the cluster.
    pub(super) fn definition(&self, id: RequestId, p: &Value) {
        let Some((_, text)) = self.text(p) else {
            return self.client.respond(id, Value::Null);
        };
        let line = p["position"]["line"].as_u64().unwrap_or(0) as usize;
        let lines = yaml::lines(&text);
        let docs = yaml::parse(&lines);
        let uri = p["textDocument"]["uri"].as_str().unwrap_or_default();
        if let Some((_, doc)) = yaml::doc_at(&docs, line).filter(|(_, d)| kustomize::is_kustomization(uri, d)) {
            let found = (|| {
                let dir = uri_to_path(uri)?.parent()?.to_path_buf();
                let root = tree::parse(&lines, doc)?;
                let r = kustomize::path_refs(&root).into_iter().find(|r| r.pos.line == line)?;
                Some(kustomize::resolve(&dir, &r).map(|target| location(&path_to_uri(&target), 0)))
            })();
            if let Some(found) = found {
                return self.client.respond(id, found.unwrap_or(Value::Null));
            }
        }
        let reference = match yaml::doc_at(&docs, line) {
            Some((_, doc)) if !doc.is_kubeconfig() && line < lines.len() => refs::reference_at(&lines, doc, line),
            _ => None,
        };
        let Some(reference) = reference else {
            return self.client.respond(id, Value::Null);
        };
        let (client, kubectl) = (self.client.clone(), self.kubectl.clone());
        let (index, roots, open) = (self.index.clone(), self.roots.clone(), self.documents.clone());

        std::thread::spawn(move || {
            let all = index.lock().unwrap().collect(&roots, &open, path_to_uri);
            let hits: Vec<Value> =
                refs::resolve(&reference, &all.entries).iter().map(|e| location(&e.uri, e.line)).collect();
            if !hits.is_empty() {
                return client.respond(id, Value::Array(hits));
            }
            let Reference::Named { kind, name, namespace } = reference else {
                client.show(3, "Kubernetes: no workload in this workspace matches that selector");
                return client.respond(id, Value::Null);
            };
            client.respond(id, live_object_location(&client, &kubectl, &kind, &name, namespace.as_deref()));
        });
    }

    // -- find usages and rename ----------------------------------------------

    pub(super) fn target(&self, p: &Value) -> Option<Target> {
        let (uri, text) = self.text(p)?;
        refs::target_at(&uri, &text, p["position"]["line"].as_u64()? as usize)
    }

    pub(super) fn references(&self, id: RequestId, p: &Value) {
        let Some(target) = self.target(p) else {
            return self.client.respond(id, Value::Null);
        };
        let with_declaration = p["context"]["includeDeclaration"].as_bool().unwrap_or(false);
        let client = self.client.clone();
        let (index, roots, open) = (self.index.clone(), self.roots.clone(), self.documents.clone());
        std::thread::spawn(move || {
            let all = index.lock().unwrap().collect(&roots, &open, path_to_uri);
            let mut out: Vec<Value> = Vec::new();
            if with_declaration {
                out.extend(target.definitions(&all).iter().map(|e| match &e.name_place {
                    Some(p) => json!({ "uri": e.uri, "range": place_range(p) }),
                    None => location(&e.uri, e.line),
                }));
            }
            let usages = target.named_usages(&all).into_iter().chain(target.selector_usages(&all));
            out.extend(usages.map(|u| json!({ "uri": u.uri, "range": place_range(&u.place) })));
            client.respond(id, Value::Array(out));
        });
    }

    pub(super) fn prepare_rename(&self, p: &Value) -> Value {
        match self.target(p) {
            Some(t) => json!({ "range": place_range(&t.place), "placeholder": t.name }),
            None => Value::Null,
        }
    }

    pub(super) fn rename(&self, id: RequestId, p: &Value) {
        let new_name = p["newName"].as_str().unwrap_or_default().trim().to_string();
        let Some(target) = self.target(p) else {
            return self.client.respond(id, Value::Null);
        };
        if let Err(e) = valid_name(&target.kind, &new_name) {
            return self.client.send(Message::Response(Response::new_err(
                id,
                lsp_server::ErrorCode::InvalidParams as i32,
                e,
            )));
        }
        let client = self.client.clone();
        let (index, roots, open) = (self.index.clone(), self.roots.clone(), self.documents.clone());
        std::thread::spawn(move || {
            let all = index.lock().unwrap().collect(&roots, &open, path_to_uri);
            let definitions = target.definitions(&all);
            let defined = !definitions.is_empty();
            let places = definitions
                .into_iter()
                .filter_map(|e| Some((&e.uri, e.name_place.as_ref()?)))
                .chain(target.named_usages(&all).into_iter().map(|u| (&u.uri, &u.place)));
            let mut changes: HashMap<String, Vec<Value>> = HashMap::new();
            for (uri, place) in places {
                let edit = json!({ "range": place_range(place), "newText": new_name });
                let edits = changes.entry(uri.clone()).or_default();
                if !edits.contains(&edit) {
                    edits.push(edit);
                }
            }
            client.respond(id, json!({ "changes": changes }));
            let old = &target.name;
            client.show(
                3,
                if defined {
                    format!("Kubernetes: renamed in files only. Applying creates `{new_name}`; delete `{old}` from the cluster yourself.")
                } else {
                    format!("Kubernetes: `{old}` isn't defined in this workspace, so only the references were changed.")
                },
            );
        });
    }

    // -- symbols -------------------------------------------------------------

    pub(super) fn symbols(&self, p: &Value) -> Value {
        let Some((_, text)) = self.text(p) else { return json!([]) };
        let lines = yaml::lines(&text);
        let symbols: Vec<Value> = yaml::parse(&lines)
            .iter()
            .filter(|d| d.kind.is_some())
            .map(|d| {
                let last = d.end.saturating_sub(1);
                let sel = d.kind_line.unwrap_or(d.start);
                json!({
                    "name": d.label(),
                    "detail": d.namespace.clone().or(d.api_version.clone()).unwrap_or_default(),
                    "kind": 19,
                    "range": {
                        "start": { "line": d.start, "character": 0 },
                        "end": { "line": last, "character": utf16_len(lines[last]) }
                    },
                    "selectionRange": {
                        "start": { "line": sel, "character": 0 },
                        "end": { "line": sel, "character": utf16_len(lines[sel]) }
                    }
                })
            })
            .collect();
        Value::Array(symbols)
    }
}
/// Names the API server would accept.
pub(super) fn valid_name(kind: &str, name: &str) -> Result<(), String> {
    let rbac = matches!(kind, "Role" | "ClusterRole" | "RoleBinding" | "ClusterRoleBinding");
    let ok = if rbac {
        !name.is_empty() && !name.contains(['/', '%', ' ']) && name != "." && name != ".."
    } else {
        let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        name.len() <= 253
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
            && edge(name.chars().next())
            && edge(name.chars().last())
    };
    if ok {
        Ok(())
    } else {
        Err(format!("`{name}` is not a valid {kind} name (use lowercase letters, digits, `-` and `.`)"))
    }
}

pub(super) fn place_range(p: &Place) -> Value {
    json!({
        "start": { "line": p.line, "character": utf16_len(&p.text[..p.start]) },
        "end": { "line": p.line, "character": utf16_len(&p.text[..p.end]) }
    })
}

pub(super) fn location(uri: &str, line: usize) -> Value {
    json!({
        "uri": uri,
        "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": 0 } }
    })
}

/// Fetches an object from the cluster into a read-only scratch file.
pub(super) fn live_object_location(client: &Client, kubectl: &Kubectl, kind: &str, name: &str, namespace: Option<&str>) -> Value {
    let args = (|| -> Result<Vec<String>, String> {
        let mut args = vec!["get".into(), safe_arg(kind, "kind")?, safe_arg(name, "name")?, "-o".into(), "yaml".into()];
        if let Some(ns) = namespace.filter(|_| !refs::is_cluster_scoped(kind)) {
            args.extend(["-n".into(), safe_arg(ns, "namespace")?]);
        }
        Ok(args)
    })();
    let fetched = args.and_then(|a| kubectl.run(&a.iter().map(String::as_str).collect::<Vec<_>>(), None));
    // Jumping to a reference shouldn't leave credentials in a file.
    let fetched = fetched.map(|t| if kind == "Secret" { manifest::redact_secret(&t) } else { t });
    match fetched.and_then(|yaml_text| {
        write_output("live", &format!("{kind}/{name}"), "yaml", &yaml_text)
            .map_err(|e| e.to_string())
            .map(|path| (path, yaml_text))
    }) {
        Ok((path, yaml_text)) => {
            let uri = path_to_uri(&path);
            let line = refs::scan(&uri, &yaml_text).entries.first().map(|e| e.line).unwrap_or(0);
            client.show(3, format!("Kubernetes: {kind}/{name} is not in this workspace; opened the live object from the cluster"));
            location(&uri, line)
        }
        Err(e) => {
            client.show(3, format!("Kubernetes: {kind}/{name} not found in the workspace or cluster ({})", e.lines().next().unwrap_or_default()));
            Value::Null
        }
    }
}
