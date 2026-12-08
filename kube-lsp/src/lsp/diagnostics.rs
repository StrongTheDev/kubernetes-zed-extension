//! Diagnostics: OpenAPI checks while typing, server-side dry-run on save,
//! reference checks and best-practice hints.

use super::*;

/// Wait for a pause in typing before checking the document.
pub(super) const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

impl Server {
    // -- diagnostics --------------------------------------------------------

    pub(super) fn next_generation(&self, uri: &str) -> u64 {
        let mut all = self.generations.lock().unwrap();
        let generation = all.entry(uri.to_string()).or_insert(0);
        *generation += 1;
        *generation
    }

    /// Checks a document in the background. `saved` (also used when a file is
    /// opened) allows calls to the cluster; otherwise only cached data is used.
    pub(super) fn publish(&self, uri: &str, saved: bool) {
        let Some(text) = self.documents.get(uri).cloned() else { return };
        if let Some(path) = uri_to_path(uri).filter(|p| helm::is_chart_file(p)) {
            return self.notice_helm(&path);
        }
        let known = self.generations.lock().unwrap().contains_key(uri);
        let is_manifest = {
            let lines = yaml::lines(&text);
            yaml::parse(&lines)
                .iter()
                .any(|d| d.api_version.is_some() || d.kind.is_some() || kustomize::is_kustomization(uri, d))
        };
        if !is_manifest && !known {
            return; // Not a Kubernetes manifest; stay out of the way.
        }
        let generation = self.next_generation(uri);
        let generations = self.generations.clone();
        let (client, uri) = (self.client.clone(), uri.to_string());
        let analysis = Analysis {
            kubectl: self.kubectl.clone(),
            options: self.options,
            roots: self.roots.clone(),
            open: self.documents.clone(),
            index: self.index.clone(),
            schemas: self.schemas.clone(),
            cluster: self.cluster.clone(),
            ignored: self.ignored.clone(),
        };
        std::thread::spawn(move || {
            let current = || generations.lock().unwrap().get(&uri) == Some(&generation);
            let publish = |diags: &[Value]| {
                if current() {
                    client.notify("textDocument/publishDiagnostics", json!({ "uri": uri, "diagnostics": diags }));
                }
            };
            if !saved {
                std::thread::sleep(DEBOUNCE);
                if !current() {
                    return;
                }
            }
            if !is_manifest {
                return publish(&[]);
            }
            let lines = yaml::lines(&text);
            let docs = yaml::parse(&lines);
            let path = uri_to_path(&uri);
            if let Some(path) = path.as_deref().filter(|_| !saved && current()) {
                buffers::record(path, &text);
            }
            let patch = path.as_deref().is_some_and(checks::is_patch);
            let mut diags = local_diagnostics(&lines, &docs);
            if saved {
                publish(&diags); // the rest may wait for the cluster
            }
            diags.extend(analysis.run(&uri, &lines, &docs, patch, saved));
            publish(&diags);
            // A kustomize patch is not a complete object, so it can't be dry-run.
            if !saved || !analysis.options.validate_on_save || patch {
                return;
            }
            let kubectl = &analysis.kubectl;
            let default_ns = kubectl.default_namespace();
            for doc in docs.iter().filter(|d| d.is_cluster_object(&lines)) {
                if !current() {
                    return;
                }
                let batches = manifest::batches(default_ns.as_deref(), &lines, &[doc]);
                let base = ["apply", "--dry-run=server", "--validate=strict", "-o", "name", "-f", "-"];
                let out = kubectl.exec(&batch_args(&base, &batches[0]), Some(&batches[0].manifest));
                if out.success {
                    continue;
                }
                let err = out.error_text();
                if is_connectivity_error(&err) {
                    client.log(format!("skipping server validation: {err}"));
                    break;
                }
                let found = server_diagnostic(&lines, doc, &err);
                // Don't repeat what the schema check already says, more precisely.
                let decoding = err.contains("cannot unmarshal") || err.contains("strict decoding error");
                let reported = |d: &Value| {
                    let line = d["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
                    d["severity"] == 1
                        && (d["range"]["start"]["line"] == found["range"]["start"]["line"]
                            || (decoding && (doc.start..doc.end).contains(&line)))
                };
                if !diags.iter().any(reported) {
                    diags.push(found);
                }
            }
            publish(&diags);
        });
    }

    /// Chart templates open as YAML unless mapped to the Helm language; say
    /// once why they get no checks here.
    pub(super) fn notice_helm(&self, path: &std::path::Path) {
        if helm::chart_root(path).is_none() || self.helm_noticed.swap(true, Ordering::Relaxed) {
            return;
        }
        let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.client.show(
            3,
            format!(
                "Kubernetes: {file} is a Helm chart template, so it isn't checked against the cluster. \
                 For Helm support, install the Helm extension and map chart templates to it \
                 (\"file_types\": {{ \"Helm\": [\"**/templates/**/*.yaml\"] }})."
            ),
        );
    }

}
pub(super) fn api_version_line(lines: &[&str], doc: &Doc) -> Option<usize> {
    (doc.start..doc.end).find(|l| yaml::key_of(lines[*l]).is_some_and(|(c, k, _)| c == 0 && k == "apiVersion"))
}

/// Everything about one document that needs no server-side dry-run.
pub(super) struct Analysis {
    kubectl: Kubectl,
    options: Options,
    roots: Vec<PathBuf>,
    open: HashMap<String, String>,
    index: Arc<Mutex<refs::Index>>,
    schemas: Arc<schema::Store>,
    cluster: Arc<cluster::Cache>,
    ignored: Arc<Vec<String>>,
}

impl Analysis {
    fn run(&self, uri: &str, lines: &[&str], docs: &[Doc], patch: bool, refresh: bool) -> Vec<Value> {
        let mut problems: Vec<Problem> = Vec::new();
        let objects = || docs.iter().filter(|d| d.is_cluster_object(lines));
        if self.options.schema_validation {
            for doc in objects() {
                let (Some(api), Some(kind)) = (&doc.api_version, &doc.kind) else { continue };
                let Some(schema) = self.schemas.get(&self.kubectl, api, refresh) else { continue };
                if let Some(root) = tree::parse(lines, doc) {
                    problems.extend(schema.validate(kind, &root, patch));
                }
            }
        }
        if self.options.check_references && !patch {
            let all = self.index.lock().unwrap().collect(&self.roots, &self.open, path_to_uri);
            let cluster = cluster::View { cache: &self.cluster, kubectl: &self.kubectl, refresh };
            for doc in objects() {
                problems.extend(checks::check(uri, lines, doc, &all, &cluster));
            }
        }
        let mut hints: Vec<Problem> = Vec::new();
        let dir = uri_to_path(uri).and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        for doc in docs.iter().filter(|d| kustomize::is_kustomization(uri, d)) {
            let Some(root) = tree::parse(lines, doc) else { continue };
            if let Some(schema) = kustomize::schema().filter(|_| self.options.schema_validation) {
                problems.extend(schema.validate(kustomize::KIND, &root, false));
            }
            if let Some(dir) = dir.as_deref().filter(|_| self.options.check_references) {
                problems.extend(kustomize::check_paths(dir, &root));
            }
            if self.options.best_practices && !self.ignored.iter().any(|r| r == kustomize::DEPRECATED_RULE) {
                hints.extend(kustomize::deprecations(&root));
            }
        }
        let mut diags: Vec<Value> = problems.iter().map(|p| problem_diagnostic(lines, p)).collect();
        for hint in &hints {
            let mut d = problem_diagnostic(lines, hint);
            d["code"] = json!(kustomize::DEPRECATED_RULE);
            diags.push(d);
        }
        if self.options.best_practices && !patch {
            for doc in objects() {
                let Some(root) = tree::parse(lines, doc) else { continue };
                for hint in lint::check(lines, doc, &root) {
                    if self.ignored.iter().any(|r| r == hint.rule) {
                        continue;
                    }
                    let mut d = problem_diagnostic(lines, &hint.problem);
                    d["code"] = json!(hint.rule);
                    diags.push(d);
                }
            }
        }
        diags
    }
}

pub(super) fn problem_diagnostic(lines: &[&str], p: &Problem) -> Value {
    let text = lines.get(p.pos.line).copied().unwrap_or_default();
    let utf16 = |chars: usize| text.chars().take(chars).map(char::len_utf16).sum::<usize>();
    let Pos { line, start, end } = p.pos;
    let start = if end == usize::MAX { start.max(text.chars().take_while(|c| c.is_whitespace()).count()) } else { start };
    json!({
        "range": {
            "start": { "line": line, "character": utf16(start) },
            "end": { "line": line, "character": utf16(end.max(start + 1)) }
        },
        "severity": p.severity,
        "source": "kubernetes",
        "message": p.message
    })
}

pub(super) fn local_diagnostics(lines: &[&str], docs: &[Doc]) -> Vec<Value> {
    let mut diags = Vec::new();
    for doc in docs.iter().filter(|d| d.api_version.is_some() || d.kind.is_some()) {
        let mut push = |line: usize, msg: &str| {
            diags.push(diagnostic(lines, line, 1, msg.to_string()));
        };
        if doc.kind.is_none() {
            push(doc.start, "Kubernetes resource is missing `kind`");
        }
        if doc.api_version.is_none() {
            push(doc.kind_line.unwrap_or(doc.start), "Kubernetes resource is missing `apiVersion`");
        }
        let exempt = doc
            .kind
            .as_deref()
            .is_some_and(|k| k.ends_with("List") || k == "Kustomization" || k.ends_with("Config"));
        let generated = lines[doc.start..doc.end].iter().any(|l| l.trim_start().starts_with("generateName:"));
        if doc.kind.is_some() && doc.name.is_none() && !exempt && !generated {
            push(doc.kind_line.unwrap_or(doc.start), "Kubernetes resource is missing `metadata.name`");
        }
    }
    diags
}

pub(super) fn server_diagnostic(lines: &[&str], doc: &Doc, err: &str) -> Value {
    // Try to point at the exact offending field, e.g. `unknown field "spec.replica"`.
    let line = ["unknown field \"", "duplicate field \""]
        .iter()
        .find_map(|needle| {
            let start = err.find(needle)? + needle.len();
            let field = &err[start..start + err[start..].find('"')?];
            yaml::find_path_line(lines, doc, field)
        })
        .or(doc.kind_line)
        .unwrap_or(doc.start);
    let severity = if err.contains("NotFound") { 2 } else { 1 };
    let message = err.trim_start_matches("Error from server").trim_start_matches(|c: char| c != ':' && c != ' ');
    diagnostic(lines, line, severity, format!("cluster dry-run: {}", message.trim_start_matches([':', ' '])))
}

pub(super) fn diagnostic(lines: &[&str], line: usize, severity: u8, message: String) -> Value {
    let text = lines.get(line).copied().unwrap_or_default();
    let indent = utf16_len(&text[..text.len() - text.trim_start().len()]);
    json!({
        "range": {
            "start": { "line": line, "character": indent },
            "end": { "line": line, "character": utf16_len(text) }
        },
        "severity": severity,
        "source": "kubernetes",
        "message": message
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_server_error_at_field() {
        let src = "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: x\nspec:\n  replica: 2\n";
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        let d = server_diagnostic(
            &lines,
            &docs[0],
            "Error from server (BadRequest): error when creating \"STDIN\": Deployment in version \"v1\" cannot be handled as a Deployment: strict decoding error: unknown field \"spec.replica\"",
        );
        assert_eq!(d["range"]["start"]["line"], 5);
    }
}
