//! Language server for Kubernetes manifests.
//!
//! Zed has no API for extension-provided panels, so the LSP surface is where
//! the IDE-style features live:
//!
//! | JetBrains feature                    | Here                                         |
//! |--------------------------------------|----------------------------------------------|
//! | Field documentation                  | hover → `kubectl explain <kind>.<path>`      |
//! | Apply / delete / diff with cluster   | code actions (`ctrl-.` / `cmd-.`)            |
//! | Describe / live YAML / logs          | code actions that open a result buffer       |
//! | Schema validation                    | OpenAPI checks while typing, dry-run on save |
//! | Field completion                     | completion from the cluster's OpenAPI v3     |
//! | Find usages / rename                 | references and rename across the workspace   |
//! | Structure view                       | document symbols (outline panel)             |

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use serde_json::{json, Value};

use crate::install::{self, TaskState};
use crate::kubectl::{is_connectivity_error, safe_arg, Kubectl};
use crate::manifest::{self, Batch};
use crate::refs::{self, Place, Reference, Target};
use crate::schema::{self, Problem, Shape, Spot};
use crate::session::{self, Session};
use crate::tree::{self, Pos};
use crate::yaml::{self, Doc};
use crate::cluster::Lookup;
use crate::{buffers, checks, cluster, forward, helm, kustomize, lint, rollout, secret, status};

mod actions;
mod completion;
mod connect;
mod diagnostics;
mod live;
mod navigation;

use actions::*;
use diagnostics::*;
use live::*;

// ---------------------------------------------------------------------------
// Client handle, shareable with worker threads.

#[derive(Clone)]
struct Client {
    sender: Arc<dyn Fn(Message) + Send + Sync>,
    next_id: Arc<AtomicI32>,
}

impl Client {
    fn send(&self, msg: Message) {
        (self.sender)(msg);
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(Message::Notification(Notification::new(method.into(), params)));
    }

    fn next_request_id(&self) -> RequestId {
        RequestId::from(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    fn request_with(&self, id: RequestId, method: &str, params: Value) {
        self.send(Message::Request(Request::new(id, method.into(), params)));
    }

    fn request(&self, method: &str, params: Value) -> RequestId {
        let id = self.next_request_id();
        self.request_with(id.clone(), method, params);
        id
    }

    fn respond(&self, id: RequestId, result: Value) {
        self.send(Message::Response(Response::new_ok(id, result)));
    }

    /// 1 = error, 2 = warning, 3 = info, 4 = log.
    fn show(&self, kind: u8, text: impl Into<String>) {
        self.notify("window/showMessage", json!({ "type": kind, "message": text.into() }));
    }

    fn log(&self, text: impl Into<String>) {
        self.notify("window/logMessage", json!({ "type": 4, "message": text.into() }));
    }

    fn open_document(&self, path: &std::path::Path) {
        self.request("window/showDocument", json!({ "uri": path_to_uri(path), "takeFocus": true }));
    }
}

// ---------------------------------------------------------------------------

/// `(kind, apiVersion)` from the discovery API.
type KindEntry = (String, String);

/// Server->client prompts awaiting the user's answer.
enum Pending {
    Delete { batch: Batch, label: String },
    /// Deletes what a kustomization builds.
    DeleteKustomization { dir: PathBuf, helm: bool, label: String },
    /// Runs `args` when the user presses `button`.
    Confirm { button: String, args: Vec<String>, label: String },
    Scale { target: String, namespace: Vec<String>, label: String },
    Ports { target: String, label: String, namespace: Option<String>, choices: Vec<(String, Vec<u16>)> },
    /// Pick a context; `kubeconfig` is set when connecting a new file.
    Context { kubeconfig: Option<String>, choices: Vec<String> },
}

struct Server {
    client: Client,
    kubectl: Kubectl,
    options: Options,
    documents: HashMap<String, String>,
    /// Bumped on every change, so a slow check can't overwrite newer results.
    generations: Arc<Mutex<HashMap<String, u64>>>,
    explain_cache: Arc<Mutex<HashMap<String, Option<String>>>>,
    /// Keyed by cluster identity, so switching clusters doesn't serve stale kinds.
    kinds_cache: Arc<Mutex<HashMap<String, Vec<KindEntry>>>>,
    pending: HashMap<RequestId, Pending>,
    /// Workspace folders, scanned for references and their targets.
    roots: Vec<PathBuf>,
    index: Arc<Mutex<refs::Index>>,
    schemas: Arc<schema::Store>,
    cluster: Arc<cluster::Cache>,
    forwards: Arc<forward::Forwards>,
    live: Arc<Live>,
    /// Best-practice rules turned off in settings.
    ignored: Arc<Vec<String>>,
    /// Said once that Helm templates are left to the Helm extension.
    helm_noticed: std::sync::atomic::AtomicBool,
}

/// Live status for inlay hints, refreshed in the background while a
/// document's hints are being looked at.
struct Live {
    store: status::Store,
    /// Objects whose hints were asked for, by document, and when.
    watched: Mutex<HashMap<String, (std::time::Instant, Vec<status::Object>)>>,
    wake: Mutex<std::sync::mpsc::Sender<()>>,
}

impl Live {
    /// Fetches again soon, e.g. after something was applied.
    fn nudge(&self) {
        self.store.expire_all();
        let _ = self.wake.lock().unwrap().send(());
    }
}

#[derive(Clone, Copy)]
struct Options {
    /// Server-side dry-run when a file is opened or saved.
    validate_on_save: bool,
    /// OpenAPI checks while typing.
    schema_validation: bool,
    /// Warnings about references that lead nowhere.
    check_references: bool,
    /// Inlay hints with each object's state in the cluster.
    live_status: bool,
    /// Hints about common mistakes (no resource limits, `:latest`, …).
    best_practices: bool,
}

pub fn run(mut kubectl: Kubectl) -> Result<(), String> {
    let (connection, io_threads) = Connection::stdio();

    let commands = actions::commands();
    let capabilities = json!({
        "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": false } },
        "hoverProvider": true,
        "completionProvider": { "triggerCharacters": [":", " "] },
        "codeActionProvider": true,
        "documentSymbolProvider": true,
        "definitionProvider": true,
        "referencesProvider": true,
        "renameProvider": { "prepareProvider": true },
        "inlayHintProvider": true,
        "executeCommandProvider": { "commands": commands },
    });
    let init = connection
        .initialize(capabilities)
        .map_err(|e| format!("initialize failed: {e}"))?;

    let opts = init.get("initializationOptions").cloned().unwrap_or(Value::Null);
    let opt_str = |key: &str| opts.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    let opt_bool = |key: &str| opts.get(key).and_then(Value::as_bool).unwrap_or(true);
    if let Some(c) = opt_str("context") {
        kubectl.context = Some(c);
    }
    if let Some(k) = opt_str("kubeconfig") {
        kubectl.kubeconfig = Some(k);
    }
    if let Some(b) = opt_str("kubectl") {
        kubectl.bin = b;
    }
    if let Some(ns) = opt_str("namespace") {
        kubectl.namespace = Some(ns);
    }
    let mut roots: Vec<PathBuf> = init["workspaceFolders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["uri"].as_str().and_then(uri_to_path))
        .collect();
    if roots.is_empty() {
        roots.extend(init["rootUri"].as_str().and_then(uri_to_path));
    }

    let (wake, wake_rx) = std::sync::mpsc::channel();
    let raw_sender = connection.sender.clone();
    let client = Client {
        sender: Arc::new(move |m| {
            let _ = raw_sender.send(m);
        }),
        next_id: Arc::new(AtomicI32::new(1)),
    };

    let mut server = Server {
        client,
        kubectl,
        options: Options {
            validate_on_save: opt_bool("validateOnSave"),
            schema_validation: opt_bool("schemaValidation"),
            check_references: opt_bool("checkReferences"),
            live_status: opt_bool("liveStatus"),
            best_practices: opt_bool("bestPractices"),
        },
        documents: HashMap::new(),
        generations: Default::default(),
        explain_cache: Default::default(),
        kinds_cache: Default::default(),
        pending: HashMap::new(),
        roots,
        index: Default::default(),
        schemas: Default::default(),
        cluster: Default::default(),
        forwards: Default::default(),
        ignored: Arc::new(
            opts["ignoreChecks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r.as_str().map(String::from))
                .collect(),
        ),
        live: Arc::new(Live { store: Default::default(), watched: Default::default(), wake: Mutex::new(wake) }),
        helm_noticed: Default::default(),
    };
    let can_refresh = init["capabilities"]["workspace"]["inlayHint"]["refreshSupport"] == true;
    watch_live(server.client.clone(), server.kubectl.clone(), server.live.clone(), wake_rx, can_refresh);

    for rule in server.ignored.iter().filter(|r| !lint::RULES.contains(&r.as_str()) && *r != kustomize::DEPRECATED_RULE) {
        server.client.log(format!("ignoreChecks: unknown rule `{rule}` (known: {})", lint::RULES.join(", ")));
    }
    let client = server.client.clone();
    std::thread::spawn(move || {
        session::sweep();
        if let Err(e) = install::refresh_launcher() {
            client.log(format!("could not update the task launcher: {e}"));
        }
    });

    for msg in &connection.receiver {
        match msg {
            Message::Request(req) => {
                if connection.handle_shutdown(&req).map_err(|e| e.to_string())? {
                    break;
                }
                server.on_request(req);
            }
            Message::Notification(n) => server.on_notification(n),
            Message::Response(resp) => server.on_response(resp),
        }
    }
    for path in server.documents.keys().filter_map(|u| uri_to_path(u)) {
        buffers::forget(&path);
    }
    server.forwards.stop_all();
    // The writer thread only stops once every sender clone is gone.
    drop(server);
    drop(connection);
    io_threads.join().map_err(|e| e.to_string())
}

impl Server {
    fn on_notification(&mut self, n: Notification) {
        let p = &n.params;
        let uri = p["textDocument"]["uri"].as_str().unwrap_or_default().to_string();
        match n.method.as_str() {
            "textDocument/didOpen" => {
                let text = p["textDocument"]["text"].as_str().unwrap_or_default().to_string();
                self.documents.insert(uri.clone(), text);
                self.publish(&uri, true);
            }
            "textDocument/didChange" => {
                if let Some(text) = p["contentChanges"]
                    .as_array()
                    .and_then(|c| c.last())
                    .and_then(|c| c["text"].as_str())
                {
                    self.documents.insert(uri.clone(), text.to_string());
                    self.publish(&uri, false);
                }
            }
            "textDocument/didSave" => {
                if let Some(path) = uri_to_path(&uri) {
                    buffers::forget(&path);
                }
                self.publish(&uri, true);
            }
            "textDocument/didClose" => {
                self.documents.remove(&uri);
                self.next_generation(&uri);
                if let Some(path) = uri_to_path(&uri) {
                    buffers::forget(&path);
                }
                self.client.notify(
                    "textDocument/publishDiagnostics",
                    json!({ "uri": uri, "diagnostics": [] }),
                );
            }
            _ => {}
        }
    }

    fn on_response(&mut self, resp: Response) {
        let Some(pending) = self.pending.remove(&resp.id) else { return };
        let Some(choice) = resp
            .response_result
            .as_ref()
            .ok()
            .and_then(|r| r["title"].as_str())
            .map(String::from)
        else {
            if let Pending::Context { kubeconfig: Some(k), .. } = pending {
                session::discard_unused(&k); // dismissed: don't keep credentials
            }
            return;
        };
        let (client, kubectl, live) = (self.client.clone(), self.kubectl.clone(), self.live.clone());
        match pending {
            Pending::Delete { batch, label } if choice == "Delete" => {
                std::thread::spawn(move || {
                    let ctx = kubectl.current_context();
                    match run_batch(&kubectl, &["delete", "-f", "-"], &batch) {
                        Ok(out) => client.show(3, format!("[{ctx}] {}", out.trim())),
                        Err(e) => client.show(1, format!("[{ctx}] delete {label} failed: {e}")),
                    }
                    live.nudge();
                });
            }
            Pending::DeleteKustomization { dir, helm, label } if choice == "Delete" => {
                std::thread::spawn(move || {
                    let ctx = kubectl.current_context();
                    let result = kustomize::build(&kubectl, &dir, helm).and_then(|built| {
                        let lines = yaml::lines(&built);
                        let docs = yaml::parse(&lines);
                        let objects: Vec<&Doc> = docs.iter().filter(|d| d.is_cluster_object(&lines)).collect();
                        let mut done = String::new();
                        for batch in manifest::batches(kubectl.default_namespace().as_deref(), &lines, &objects) {
                            done.push_str(&run_batch(&kubectl, &["delete", "--ignore-not-found", "-f", "-"], &batch)?);
                        }
                        Ok(done)
                    });
                    match result {
                        Ok(out) if out.trim().is_empty() => client.show(3, format!("[{ctx}] nothing of {label} was in the cluster")),
                        Ok(out) => client.show(3, format!("[{ctx}] {}", summarize(&out))),
                        Err(e) => client.show(1, format!("[{ctx}] delete {label} failed: {e}")),
                    }
                    live.nudge();
                });
            }
            Pending::Confirm { button, args, label } if choice == button => {
                std::thread::spawn(move || {
                    let ctx = kubectl.current_context();
                    match kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
                        Ok(out) => client.show(3, format!("[{ctx}] {}", summarize(&out))),
                        Err(e) => client.show(1, format!("[{ctx}] {} {label} failed: {e}", button.to_lowercase())),
                    }
                    live.nudge();
                });
            }
            Pending::Scale { target, namespace, label } => {
                let Ok(replicas) = choice.parse::<u32>() else { return };
                std::thread::spawn(move || {
                    let ctx = kubectl.current_context();
                    let mut args = vec!["scale".to_string(), target, format!("--replicas={replicas}")];
                    args.extend(namespace);
                    match kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
                        Ok(out) => client.show(3, format!("[{ctx}] {}", summarize(&out))),
                        Err(e) => client.show(1, format!("[{ctx}] scale {label} failed: {e}")),
                    }
                    live.nudge();
                });
            }
            Pending::Ports { target, label, namespace, choices } => {
                let Some((_, ports)) = choices.into_iter().find(|(c, _)| *c == choice) else { return };
                self.start_forward(target, label, namespace, ports);
            }
            Pending::Context { kubeconfig, choices } if choices.contains(&choice) => {
                let kubeconfig = kubeconfig.or_else(|| session::load().kubeconfig);
                self.activate(Session { kubeconfig, context: Some(choice), namespace: None });
            }
            Pending::Context { kubeconfig: Some(k), .. } => session::discard_unused(&k), // "Cancel"
            _ => {}
        }
    }

    fn on_request(&mut self, req: Request) {
        let id = req.id.clone();
        let p = req.params;
        match req.method.as_str() {
            "textDocument/hover" => self.hover(id, &p),
            "textDocument/completion" => self.completion(id, &p),
            "textDocument/definition" => self.definition(id, &p),
            "textDocument/references" => self.references(id, &p),
            "textDocument/prepareRename" => {
                let result = self.prepare_rename(&p);
                self.client.respond(id, result);
            }
            "textDocument/rename" => self.rename(id, &p),
            "textDocument/inlayHint" => {
                let result = self.inlay_hints(&p);
                self.client.respond(id, result);
            }
            "textDocument/codeAction" => {
                let result = self.code_actions(&p);
                self.client.respond(id, result);
            }
            "textDocument/documentSymbol" => {
                let result = self.symbols(&p);
                self.client.respond(id, result);
            }
            "workspace/executeCommand" => {
                self.execute(&p);
                self.client.respond(id, Value::Null);
            }
            _ => self.client.send(Message::Response(Response::new_err(
                id,
                lsp_server::ErrorCode::MethodNotFound as i32,
                format!("unsupported: {}", req.method),
            ))),
        }
    }

    fn text(&self, params: &Value) -> Option<(String, String)> {
        let uri = params["textDocument"]["uri"].as_str()?.to_string();
        let text = self.documents.get(&uri)?.clone();
        Some((uri, text))
    }

}

fn path_to_uri(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from(if raw.starts_with('/') { "file://" } else { "file:///" });
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                decoded.push(b);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let mut path = String::from_utf8(decoded).ok()?;
    // file:///C:/x -> C:/x on Windows
    if cfg!(windows) && path.len() > 2 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' {
        path.remove(0);
    }
    Some(path.into())
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Converts an LSP UTF-16 column to a byte index into `line`.
fn byte_index(line: &str, utf16_col: usize) -> usize {
    let mut units = 0;
    for (i, c) in line.char_indices() {
        if units >= utf16_col {
            return i;
        }
        units += c.len_utf16();
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_roundtrip() {
        let p = std::path::Path::new(if cfg!(windows) { r"C:\Users\a b\x.yaml" } else { "/home/a b/x.yaml" });
        let back = uri_to_path(&path_to_uri(p)).unwrap();
        assert_eq!(back.to_string_lossy().replace('\\', "/"), p.to_string_lossy().replace('\\', "/"));
    }

    #[test]
    fn kubeconfig_is_never_a_cluster_object() {
        let src = "apiVersion: v1\nkind: Config\nclusters: []\ncontexts: []\n";
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        assert!(docs[0].is_kubeconfig());
        assert!(!docs[0].is_cluster_object(&lines));
    }

    #[test]
    fn uri_encoding() {
        assert_eq!(
            path_to_uri(std::path::Path::new(r"C:\Users\a b\x.yaml")),
            "file:///C:/Users/a%20b/x.yaml"
        );
    }
}
