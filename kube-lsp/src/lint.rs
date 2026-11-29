//! Best-practice hints: things the API server accepts but that often cause
//! trouble later (`:latest` images, no resource requests, privileged pods,
//! removed API versions, …).
//!
//! Each hint has a rule id. Silence one with `# kube-lsp: ignore <rule>` on
//! the line or the line above, or for all files with the `ignoreChecks`
//! setting.

use crate::schema::Problem;
use crate::tree::{Node, Pos};
use crate::yaml::Doc;

pub struct Hint {
    pub rule: &'static str,
    pub problem: Problem,
}

pub const RULES: &[&str] = &[
    "deprecated-api",
    "image-tag",
    "resources",
    "readiness-probe",
    "privileged",
    "host-namespaces",
    "run-as-root",
    "capabilities",
    "host-path",
    "plaintext-secret",
];

/// `(old apiVersion, kinds or empty for all, removed in, replacement)`.
const REMOVED: &[(&str, &[&str], &str, Option<&str>)] = &[
    ("extensions/v1beta1", &["Ingress"], "1.22", Some("networking.k8s.io/v1")),
    ("extensions/v1beta1", &["NetworkPolicy"], "1.16", Some("networking.k8s.io/v1")),
    ("extensions/v1beta1", &["PodSecurityPolicy"], "1.16", None),
    ("extensions/v1beta1", &[], "1.16", Some("apps/v1")),
    ("apps/v1beta1", &[], "1.16", Some("apps/v1")),
    ("apps/v1beta2", &[], "1.16", Some("apps/v1")),
    ("networking.k8s.io/v1beta1", &[], "1.22", Some("networking.k8s.io/v1")),
    ("batch/v1beta1", &[], "1.25", Some("batch/v1")),
    ("policy/v1beta1", &["PodSecurityPolicy"], "1.25", None),
    ("policy/v1beta1", &[], "1.25", Some("policy/v1")),
    ("autoscaling/v2beta1", &[], "1.25", Some("autoscaling/v2")),
    ("autoscaling/v2beta2", &[], "1.26", Some("autoscaling/v2")),
    ("rbac.authorization.k8s.io/v1beta1", &[], "1.22", Some("rbac.authorization.k8s.io/v1")),
    ("apiextensions.k8s.io/v1beta1", &[], "1.22", Some("apiextensions.k8s.io/v1")),
    ("admissionregistration.k8s.io/v1beta1", &[], "1.22", Some("admissionregistration.k8s.io/v1")),
    ("storage.k8s.io/v1beta1", &["CSIStorageCapacity"], "1.27", Some("storage.k8s.io/v1")),
    ("storage.k8s.io/v1beta1", &[], "1.22", Some("storage.k8s.io/v1")),
    ("scheduling.k8s.io/v1beta1", &[], "1.22", Some("scheduling.k8s.io/v1")),
    ("certificates.k8s.io/v1beta1", &[], "1.22", Some("certificates.k8s.io/v1")),
    ("coordination.k8s.io/v1beta1", &[], "1.22", Some("coordination.k8s.io/v1")),
    ("discovery.k8s.io/v1beta1", &[], "1.25", Some("discovery.k8s.io/v1")),
    ("events.k8s.io/v1beta1", &[], "1.25", Some("events.k8s.io/v1")),
    ("node.k8s.io/v1beta1", &[], "1.25", Some("node.k8s.io/v1")),
    ("flowcontrol.apiserver.k8s.io/v1beta1", &[], "1.26", Some("flowcontrol.apiserver.k8s.io/v1")),
    ("flowcontrol.apiserver.k8s.io/v1beta2", &[], "1.29", Some("flowcontrol.apiserver.k8s.io/v1")),
    ("flowcontrol.apiserver.k8s.io/v1beta3", &[], "1.32", Some("flowcontrol.apiserver.k8s.io/v1")),
];

/// `(removed in, replacement)` when `api_version` of `kind` no longer exists.
pub fn removed_api(api_version: &str, kind: &str) -> Option<(&'static str, Option<&'static str>)> {
    REMOVED
        .iter()
        .find(|(v, kinds, ..)| *v == api_version && (kinds.is_empty() || kinds.contains(&kind)))
        .map(|(_, _, when, new)| (*when, *new))
}

const LONG_RUNNING: &[&str] = &["Deployment", "StatefulSet", "DaemonSet", "ReplicaSet", "ReplicationController"];

fn pod_spec<'a>(root: &'a Node, kind: &str) -> Option<&'a Node> {
    match kind {
        "Pod" => root.get("spec"),
        "CronJob" => root.at(&["spec", "jobTemplate", "spec", "template", "spec"]),
        k if LONG_RUNNING.contains(&k) || k == "Job" => root.at(&["spec", "template", "spec"]),
        _ => None,
    }
}

pub fn check(lines: &[&str], doc: &Doc, root: &Node) -> Vec<Hint> {
    let mut out = Vec::new();
    let kind = doc.kind.as_deref().unwrap_or_default();
    let mut hint = |rule: &'static str, pos: Pos, severity: u8, message: String| {
        if !suppressed(lines, pos.line, rule) {
            out.push(Hint { rule, problem: Problem { pos, severity, message } });
        }
    };
    if let (Some(api), Some(node)) = (doc.api_version.as_deref(), root.get("apiVersion")) {
        if let Some((when, new)) = removed_api(api, kind) {
            let instead = new.map(|n| format!("; use `{n}`")).unwrap_or_else(|| ", with no replacement".into());
            hint("deprecated-api", node.pos, 2, format!("`{api}` {kind} was removed in Kubernetes {when}{instead}"));
        }
    }
    let Some(spec) = pod_spec(root, kind) else { return out };
    let truthy = |n: Option<&Node>| n.and_then(Node::str) == Some("true");

    for field in ["hostNetwork", "hostPID", "hostIPC"] {
        if let Some(node) = spec.get(field).filter(|n| truthy(Some(n))) {
            hint("host-namespaces", node.pos, 2, format!("`{field}: true` gives the pod the node's {}", &field[4..]));
        }
    }
    for volume in spec.get("volumes").map(Node::items).unwrap_or_default() {
        if let Some(node) = volume.get("hostPath") {
            let name = volume.get("name").and_then(Node::str).unwrap_or("?");
            let pos = volume.get("name").map_or(node.pos, |n| n.pos);
            hint("host-path", pos, 3, format!("volume `{name}` mounts a directory of the node (hostPath); the pod sees the node's files and is tied to it"));
        }
    }
    if let Some(node) = spec.at(&["securityContext", "runAsUser"]).filter(|n| n.str() == Some("0")) {
        hint("run-as-root", node.pos, 2, "the pod runs as root (runAsUser: 0)".into());
    }

    let groups = [("containers", true), ("initContainers", false), ("ephemeralContainers", false)];
    for (group, main) in groups {
        for c in spec.get(group).map(Node::items).unwrap_or_default() {
            let name = c.get("name").and_then(Node::str).unwrap_or("?");
            let at = c.get("name").map_or(c.pos, |n| n.pos);

            if let Some(image) = c.get("image") {
                if let Some(problem) = image.str().and_then(image_problem) {
                    hint("image-tag", image.pos, 3, problem);
                }
            }
            let sc = c.get("securityContext");
            if let Some(node) = sc.and_then(|s| s.get("privileged")).filter(|n| truthy(Some(n))) {
                hint("privileged", node.pos, 2, format!("container `{name}` is privileged: it has full access to the node"));
            }
            if let Some(node) = sc.and_then(|s| s.get("runAsUser")).filter(|n| n.str() == Some("0")) {
                hint("run-as-root", node.pos, 2, format!("container `{name}` runs as root (runAsUser: 0)"));
            }
            for cap in sc.and_then(|s| s.at(&["capabilities", "add"])).map(Node::items).unwrap_or_default() {
                if let Some(text) = cap.str().filter(|t| matches!(*t, "ALL" | "SYS_ADMIN" | "NET_ADMIN" | "SYS_PTRACE")) {
                    hint("capabilities", cap.pos, 2, format!("capability `{text}` gives container `{name}` power over the node"));
                }
            }
            for env in c.get("env").map(Node::items).unwrap_or_default() {
                let (Some(var), Some(value)) = (env.get("name").and_then(Node::str), env.get("value")) else { continue };
                let text = value.str().unwrap_or_default();
                if looks_secret(var) && !text.is_empty() && !text.contains(['$', '{']) {
                    hint("plaintext-secret", value.pos, 2, format!("`{var}` looks like a secret written in plain text; use `valueFrom.secretKeyRef`"));
                }
            }
            if !main {
                continue;
            }
            let resources = c.get("resources");
            let requests = resources.and_then(|r| r.get("requests")).is_some_and(|r| !r.entries().is_empty());
            let memory_limit = resources.and_then(|r| r.at(&["limits", "memory"])).is_some();
            let missing = match (requests, memory_limit) {
                (false, false) => Some("no resource requests and no memory limit"),
                (false, true) => Some("no resource requests, so the scheduler can't plan for it"),
                (true, false) => Some("no memory limit, so it can use all of the node's memory"),
                (true, true) => None,
            };
            if let Some(what) = missing {
                hint("resources", at, 3, format!("container `{name}` sets {what}"));
            }
            let serves = c.get("ports").is_some_and(|p| !p.items().is_empty());
            if LONG_RUNNING.contains(&kind) && serves && c.get("readinessProbe").is_none() {
                hint("readiness-probe", at, 4, format!("container `{name}` has no readinessProbe, so it gets traffic before it is ready"));
            }
        }
    }
    out
}

/// What is wrong with an image reference, if anything.
fn image_problem(image: &str) -> Option<String> {
    if image.is_empty() || image.contains(['$', '{']) || image.contains('@') {
        return None; // templated, or pinned by digest
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    match last.split_once(':') {
        None => Some(format!("image `{image}` has no tag, so it means `:latest`; pin a version")),
        Some((_, "latest")) => Some(format!("image `{image}` uses `:latest`; pin a version so every node runs the same one")),
        Some(_) => None,
    }
}

fn looks_secret(var: &str) -> bool {
    let v = var.to_ascii_uppercase();
    ["PASSWORD", "PASSWD", "SECRET", "TOKEN", "API_KEY", "APIKEY", "PRIVATE_KEY", "CREDENTIAL"].iter().any(|w| v.contains(w))
        && !v.ends_with("_FILE")
        && !v.ends_with("_PATH")
        && !v.contains("SECRET_NAME")
}

/// `# kube-lsp: ignore` (all rules) or `# kube-lsp: ignore image-tag resources`
/// on the line or the line above.
fn suppressed(lines: &[&str], line: usize, rule: &str) -> bool {
    let says = |l: &str| {
        let Some(at) = l.find("kube-lsp: ignore") else { return false };
        let rest = l[at + "kube-lsp: ignore".len()..].trim();
        rest.is_empty() || rest.split([' ', ',']).any(|r| r == rule)
    };
    lines.get(line).is_some_and(|l| says(l)) || line.checked_sub(1).and_then(|l| lines.get(l)).is_some_and(|l| says(l))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tree, yaml};

    fn rules(src: &str) -> Vec<(usize, &'static str)> {
        let lines = yaml::lines(src);
        let docs = yaml::parse(&lines);
        let root = tree::parse(&lines, &docs[0]).unwrap();
        check(&lines, &docs[0], &root).into_iter().map(|h| (h.problem.pos.line, h.rule)).collect()
    }

    const GOOD: &str = "\
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
spec:
  template:
    spec:
      containers:
        - name: app
          image: nginx:1.27
          ports:
            - containerPort: 80
          readinessProbe:
            httpGet: {path: /, port: 80}
          resources:
            requests: {cpu: 100m, memory: 64Mi}
            limits: {memory: 128Mi}
          env:
            - name: DB_PASSWORD
              valueFrom:
                secretKeyRef: {name: db, key: password}
            - name: TOKEN_FILE
              value: /run/token
";

    #[test]
    fn good_manifests_are_quiet() {
        assert_eq!(rules(GOOD), vec![]);
    }

    #[test]
    fn finds_problems() {
        let src = GOOD
            .replace("nginx:1.27", "nginx")
            .replace("          readinessProbe:\n            httpGet: {path: /, port: 80}\n", "")
            .replace("            limits: {memory: 128Mi}\n", "")
            .replace("      containers:", "      hostNetwork: true\n      containers:")
            .replace("            - name: TOKEN_FILE\n              value: /run/token", "            - name: API_TOKEN\n              value: abc123");
        assert_eq!(
            rules(&src),
            vec![(7, "host-namespaces"), (10, "image-tag"), (20, "plaintext-secret"), (9, "resources"), (9, "readiness-probe")]
        );
    }

    #[test]
    fn removed_apis_and_suppression() {
        let src = "apiVersion: extensions/v1beta1\nkind: Ingress\nmetadata:\n  name: x\n";
        assert_eq!(rules(src), vec![(0, "deprecated-api")]);
        assert_eq!(removed_api("extensions/v1beta1", "Deployment"), Some(("1.16", Some("apps/v1"))));
        assert_eq!(removed_api("apps/v1", "Deployment"), None);
        let src = GOOD.replace("image: nginx:1.27", "image: nginx:latest # kube-lsp: ignore image-tag");
        assert_eq!(rules(&src), vec![]);
        assert_eq!(image_problem("registry:5000/team/app"), Some("image `registry:5000/team/app` has no tag, so it means `:latest`; pin a version".into()));
        assert_eq!(image_problem("app@sha256:abc"), None);
    }
}
