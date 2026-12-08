//! Hover and completion: fields from the cluster's OpenAPI schema, values
//! that name other objects, and kustomization fields and paths.

use super::*;

/// Used when the cluster is unreachable so completion still helps offline.
pub(super) const FALLBACK_KINDS: &[(&str, &str)] = &[
    ("ConfigMap", "v1"),
    ("CronJob", "batch/v1"),
    ("DaemonSet", "apps/v1"),
    ("Deployment", "apps/v1"),
    ("HorizontalPodAutoscaler", "autoscaling/v2"),
    ("Ingress", "networking.k8s.io/v1"),
    ("Job", "batch/v1"),
    ("Namespace", "v1"),
    ("NetworkPolicy", "networking.k8s.io/v1"),
    ("PersistentVolumeClaim", "v1"),
    ("Pod", "v1"),
    ("Role", "rbac.authorization.k8s.io/v1"),
    ("RoleBinding", "rbac.authorization.k8s.io/v1"),
    ("Secret", "v1"),
    ("Service", "v1"),
    ("ServiceAccount", "v1"),
    ("StatefulSet", "apps/v1"),
];

impl Server {
    // -- hover ---------------------------------------------------------------

    pub(super) fn hover(&self, id: RequestId, p: &Value) {
        let Some((_, text)) = self.text(p) else {
            return self.client.respond(id, Value::Null);
        };
        let line = p["position"]["line"].as_u64().unwrap_or(0) as usize;
        let lines = yaml::lines(&text);
        let docs = yaml::parse(&lines);
        let Some((_, doc)) = yaml::doc_at(&docs, line) else {
            return self.client.respond(id, Value::Null);
        };
        if kustomize::is_kustomization(p["textDocument"]["uri"].as_str().unwrap_or_default(), doc) {
            let result = kustomization_hover(&lines, doc, line);
            return self.client.respond(id, result);
        }
        let (Some(kind), Some(api)) = (doc.kind.clone(), doc.api_version.clone()) else {
            return self.client.respond(id, Value::Null);
        };
        if doc.is_kubeconfig() {
            return self.client.respond(id, Value::Null);
        }
        let path = yaml::key_path(&lines, doc.start, line);
        if path.is_empty() {
            return self.client.respond(id, Value::Null);
        }
        let target = if path.len() == 1 && (path[0] == "kind" || path[0] == "apiVersion") {
            kind.clone()
        } else {
            format!("{kind}.{}", path.join("."))
        };
        let line_len = utf16_len(lines[line]);
        let (client, kubectl, cache) =
            (self.client.clone(), self.kubectl.clone(), self.explain_cache.clone());

        std::thread::spawn(move || {
            let key = format!("{}|{api}|{target}", kubectl.identity());
            let cached = cache.lock().unwrap().get(&key).cloned();
            let doc_text = cached.unwrap_or_else(|| {
                let out = kubectl.exec(&["explain", &target, &format!("--api-version={api}")], None);
                let text = out.success.then(|| out.stdout.trim().to_string());
                // Don't cache connectivity failures; the cluster may come back.
                if out.success || !is_connectivity_error(&out.error_text()) {
                    cache.lock().unwrap().insert(key, text.clone());
                }
                text
            });
            let result = match doc_text {
                Some(t) => json!({
                    "contents": { "kind": "markdown", "value": format!("**{target}** `{api}`\n\n```text\n{t}\n```") },
                    "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": line_len } }
                }),
                None => Value::Null,
            };
            client.respond(id, result);
        });
    }

    // -- completion ----------------------------------------------------------

    pub(super) fn completion(&self, id: RequestId, p: &Value) {
        let Some((uri, text)) = self.text(p) else {
            return self.client.respond(id, Value::Null);
        };
        let line_no = p["position"]["line"].as_u64().unwrap_or(0) as usize;
        let character = p["position"]["character"].as_u64().unwrap_or(0) as usize;
        let lines = yaml::lines(&text);
        let Some(line) = lines.get(line_no) else {
            return self.client.respond(id, Value::Null);
        };
        let prefix = &line[..byte_index(line, character)];
        let docs = yaml::parse(&lines);
        if let Some((_, doc)) = yaml::doc_at(&docs, line_no).filter(|(_, d)| kustomize::is_kustomization(&uri, d)) {
            let result = kustomization_completion(&uri, &lines, doc, line_no, prefix.len());
            return self.client.respond(id, result);
        }

        let (field, value) = if let Some(v) = prefix.strip_prefix("kind:") {
            ("kind", v)
        } else if let Some(v) = prefix.strip_prefix("apiVersion:") {
            ("apiVersion", v)
        } else {
            return self.complete_field(id, &lines, line_no, prefix.len());
        };
        let typed = value.trim_start();
        let start = utf16_len(&prefix[..prefix.len() - typed.len()]);
        let need_space = !value.starts_with(' ');
        let range = json!({
            "start": { "line": line_no, "character": start },
            "end": { "line": line_no, "character": character }
        });
        let (client, kubectl, cache) =
            (self.client.clone(), self.kubectl.clone(), self.kinds_cache.clone());

        std::thread::spawn(move || {
            let identity = kubectl.identity();
            let cached = cache.lock().unwrap().get(&identity).cloned();
            let kinds = cached
                .or_else(|| {
                    let found = kubectl.api_resources().ok()?;
                    cache.lock().unwrap().insert(identity, found.clone());
                    Some(found)
                })
                .unwrap_or_else(|| {
                    FALLBACK_KINDS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
                });
            let mut seen = std::collections::BTreeSet::new();
            let items: Vec<Value> = kinds
                .iter()
                .filter_map(|(kind, api)| {
                    let (label, detail) = if field == "kind" {
                        (kind.clone(), api.clone())
                    } else {
                        (api.clone(), String::new())
                    };
                    seen.insert(label.clone()).then(|| {
                        let insert = if need_space { format!(" {label}") } else { label.clone() };
                        json!({
                            "label": label,
                            "detail": detail,
                            "kind": 7,
                            "textEdit": { "range": range, "newText": insert }
                        })
                    })
                })
                .collect();
            client.respond(id, json!({ "isIncomplete": false, "items": items }));
        });
    }

    /// Field names and values from the cluster's schemas.
    pub(super) fn complete_field(&self, id: RequestId, lines: &[&str], line: usize, col: usize) {
        let docs = yaml::parse(lines);
        let found = yaml::doc_at(&docs, line).and_then(|(_, doc)| {
            let target = (doc.api_version.clone()?, doc.kind.clone()?);
            (!doc.is_kubeconfig()).then_some(())?;
            Some((target, schema::spot(lines, doc, line, col)?))
        });
        let Some(((api, kind), spot)) = found else {
            return self.client.respond(id, Value::Null);
        };
        let text = lines[line].to_string();
        let wanted = yaml::doc_at(&docs, line).and_then(|(_, doc)| wanted_values(lines, doc, line, &spot));
        let (client, kubectl, schemas) = (self.client.clone(), self.kubectl.clone(), self.schemas.clone());
        let (index, roots, open, cache) =
            (self.index.clone(), self.roots.clone(), self.documents.clone(), self.cluster.clone());
        std::thread::spawn(move || {
            let mut items = Vec::new();
            if let (Some(wanted), Spot::Value { col: start, needs_space, .. }) = (&wanted, &spot) {
                let all = index.lock().unwrap().collect(&roots, &open, path_to_uri);
                let cluster = cluster::View { cache: &cache, kubectl: &kubectl, refresh: true };
                let edit = |name: &str| {
                    json!({
                        "range": {
                            "start": { "line": line, "character": utf16_len(&text[..*start]) },
                            "end": { "line": line, "character": utf16_len(&text[..col]) }
                        },
                        "newText": format!("{}{name}", if *needs_space { " " } else { "" })
                    })
                };
                items.extend(value_candidates(wanted, &all, &cluster).into_iter().map(|(name, detail)| {
                    json!({ "label": name, "kind": 12, "detail": detail, "filterText": name, "textEdit": edit(&name) })
                }));
            }
            if let Some(d) = schemas.get(&kubectl, &api, true) {
                items.extend(completion_items(&d, &kind, &spot, line, &text, col));
            }
            client.respond(id, json!({ "isIncomplete": false, "items": items }));
        });
    }

}
/// Values that name other objects, which completion can offer.
#[derive(Debug, PartialEq)]
pub(super) enum Wanted {
    Names { kind: String, namespace: Option<String> },
    Keys { kind: String, name: String, namespace: Option<String> },
    Namespaces,
}

pub(super) fn wanted_values(lines: &[&str], doc: &Doc, line: usize, spot: &Spot) -> Option<Wanted> {
    let Spot::Value { path, .. } = spot else { return None };
    if let Some((kind, namespace)) = refs::named_kind_at(lines, doc, line) {
        return Some(Wanted::Names { kind, namespace });
    }
    let parent = path.len().checked_sub(2).map(|i| path[i].as_str()).unwrap_or("");
    match (parent, path.last()?.as_str()) {
        ("configMapKeyRef" | "secretKeyRef", "key") => {
            let siblings = yaml::siblings(lines, doc, line);
            let name = siblings.into_iter().find(|(k, v)| k == "name" && !v.is_empty())?.1;
            let kind = if parent == "secretKeyRef" { "Secret" } else { "ConfigMap" };
            Some(Wanted::Keys { kind: kind.into(), name, namespace: doc.namespace.clone() })
        }
        ("metadata", "namespace") if path.len() == 2 => Some(Wanted::Namespaces),
        ("subjects" | "", "namespace") => Some(Wanted::Namespaces),
        _ => None,
    }
}

/// `(value, where it was found)`, from the workspace and the cluster.
pub(super) fn value_candidates(wanted: &Wanted, all: &refs::Contents, cluster: &cluster::View) -> Vec<(String, String)> {
    let mut found: std::collections::BTreeMap<String, (bool, bool)> = Default::default();
    let fits = |a: &Option<String>, b: &Option<String>| a.is_none() || b.is_none() || a == b;
    let (label, local, remote): (String, Vec<String>, Option<Arc<std::collections::HashSet<String>>>) = match wanted {
        Wanted::Names { kind, namespace } => (
            kind.clone(),
            all.entries
                .iter()
                .filter(|e| &e.kind == kind && (refs::is_cluster_scoped(kind) || fits(&e.namespace, namespace)))
                .map(|e| e.name.clone())
                .collect(),
            cluster.names(kind, namespace.as_deref().filter(|_| !refs::is_cluster_scoped(kind))),
        ),
        Wanted::Keys { kind, name, namespace } => {
            let local: Vec<String> = all
                .entries
                .iter()
                .filter(|e| &e.kind == kind && &e.name == name && fits(&e.namespace, namespace))
                .flat_map(|e| e.keys.clone().unwrap_or_default())
                .collect();
            let remote = if local.is_empty() { cluster.keys(kind, name, namespace.as_deref()) } else { None };
            (format!("key of {kind} {name}"), local, remote)
        }
        Wanted::Namespaces => (
            "Namespace".into(),
            all.entries.iter().filter(|e| e.kind == "Namespace").map(|e| e.name.clone()).collect(),
            cluster.names("Namespace", None),
        ),
    };
    for name in local {
        found.entry(name).or_default().0 = true;
    }
    for name in remote.iter().flat_map(|r| r.iter()) {
        found.entry(name.clone()).or_default().1 = true;
    }
    found
        .into_iter()
        .map(|(name, (here, there))| {
            let place = match (here, there) {
                (true, true) => "workspace and cluster",
                (true, false) => "workspace",
                _ => "cluster",
            };
            (name, format!("{label} · {place}"))
        })
        .collect()
}

/// Field documentation from the built-in kustomization schema.
pub(super) fn kustomization_hover(lines: &[&str], doc: &Doc, line: usize) -> Value {
    let path = yaml::key_path(lines, doc.start, line);
    let (Some(schema), Some((name, parent))) = (kustomize::schema(), path.split_last()) else { return Value::Null };
    let Some(field) = schema.at(kustomize::KIND, parent).map(|s| schema.fields(s)).and_then(|fields| {
        fields.into_iter().find(|f| f.name == *name)
    }) else {
        return Value::Null;
    };
    json!({
        "contents": { "kind": "markdown", "value": format!("**{}** `{}`\n\n{}", path.join("."), field.type_label, field.description) },
        "range": { "start": { "line": line, "character": 0 }, "end": { "line": line, "character": utf16_len(lines[line]) } }
    })
}

/// Fields from the built-in schema, and files and folders where a path goes.
pub(super) fn kustomization_completion(uri: &str, lines: &[&str], doc: &Doc, line: usize, col: usize) -> Value {
    let Some(spot) = schema::spot(lines, doc, line, col) else { return Value::Null };
    let text = lines[line];
    let items: Vec<Value> = match kustomize::path_at(&spot) {
        Some(expect) => {
            let (start, end, space) = match &spot {
                Spot::Key { col: start, end, .. } => (*start, *end, false),
                Spot::Value { col: start, needs_space, .. } => (*start, col, *needs_space),
            };
            let file = uri_to_path(uri);
            let Some(dir) = file.as_deref().and_then(std::path::Path::parent) else { return Value::Null };
            let range = json!({
                "start": { "line": line, "character": utf16_len(&text[..start]) },
                "end": { "line": line, "character": utf16_len(&text[..end]) }
            });
            kustomize::candidates(dir, &text[start..col], expect, file.as_deref())
                .into_iter()
                .map(|c| {
                    json!({
                        "label": c.label,
                        "kind": if c.detail == "file" { 17 } else { 19 },
                        "detail": c.detail,
                        "filterText": c.insert,
                        "sortText": format!("{}{}", c.rank, c.label),
                        "textEdit": { "range": range, "newText": format!("{}{}", if space { " " } else { "" }, c.insert) }
                    })
                })
                .collect()
        }
        None => match kustomize::schema() {
            Some(schema) => completion_items(schema, kustomize::KIND, &spot, line, text, col),
            None => Vec::new(),
        },
    };
    json!({ "isIncomplete": false, "items": items })
}

pub(super) fn completion_items(
    doc: &schema::Document,
    kind: &str,
    spot: &Spot,
    line: usize,
    text: &str,
    cursor: usize,
) -> Vec<Value> {
    let range = |start: usize, end: usize| {
        json!({
            "start": { "line": line, "character": utf16_len(&text[..start]) },
            "end": { "line": line, "character": utf16_len(&text[..end]) }
        })
    };
    let value_items = |schema: &Value, range: Value, prefix: &str| -> Vec<Value> {
        doc.allowed_values(schema)
            .into_iter()
            .map(|v| {
                json!({
                    "label": v,
                    "kind": 12,
                    "filterText": v,
                    "textEdit": { "range": range, "newText": format!("{prefix}{v}") }
                })
            })
            .collect()
    };
    match spot {
        Spot::Value { path, col, needs_space } => {
            let Some(schema) = doc.at(kind, path) else { return Vec::new() };
            if doc.is_list(schema) {
                return Vec::new(); // list items go on their own lines
            }
            value_items(schema, range(*col, cursor), if *needs_space { " " } else { "" })
        }
        Spot::Key { parent, col, in_item, taken, end, has_colon } => {
            let Some(schema) = doc.at(kind, parent) else { return Vec::new() };
            let range = range(*col, *end);
            let dash = if doc.is_list(schema) && !in_item && taken.is_empty() { "- " } else { "" };
            let fields = doc.fields(schema);
            if fields.is_empty() {
                // A list of plain values, such as `accessModes`.
                return if doc.is_list(schema) { value_items(schema, range, dash) } else { Vec::new() };
            }
            let pad = " ".repeat(col + dash.len() + 2);
            fields
                .into_iter()
                .filter(|f| !taken.contains(&f.name))
                .map(|f| {
                    let tail = match f.shape {
                        _ if *has_colon => String::new(),
                        Shape::Object => format!(":\n{pad}"),
                        Shape::List => format!(":\n{pad}- "),
                        Shape::Scalar | Shape::Any => ": ".to_string(),
                    };
                    let required = if f.required { " (required)" } else { "" };
                    json!({
                        "label": f.name,
                        "kind": 10,
                        "detail": format!("{}{required}", f.type_label),
                        "documentation": { "kind": "markdown", "value": f.description },
                        "filterText": f.name,
                        "sortText": format!("{}{}", if f.required { 0 } else { 1 }, f.name),
                        // The text carries its own indentation.
                        "insertTextMode": 1,
                        "textEdit": { "range": range, "newText": format!("{dash}{}{tail}", f.name) }
                    })
                })
                .collect()
        }
    }
}
