//! Commands that stay open in Zed's terminal: following logs, a shell in a
//! pod, port-forwarding. They run as Zed tasks, usually for the resource
//! under the cursor (`--at-cursor`, which reads `ZED_FILE`/`ZED_ROW`).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::cli::choose;
use crate::kubectl::{safe_arg, Kubectl};

pub const WORKLOADS: &[&str] = &["Deployment", "StatefulSet", "DaemonSet", "ReplicaSet", "Job"];

/// How often the log follower looks for new pods.
const POLL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct Options {
    pub target: Option<String>,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub namespace: Option<String>,
    pub container: Option<String>,
    pub tail: Option<u32>,
    /// Extra positional arguments (ports for `port-forward`).
    pub rest: Vec<String>,
}

/// The object a command works on.
#[derive(Debug, Clone, PartialEq)]
struct Picked {
    /// `pod`, `deployment`, `service`, …
    kind: String,
    name: String,
    namespace: Option<String>,
    /// Pod labels the object selects, when known without asking the cluster.
    labels: Vec<(String, String)>,
    ports: Vec<u16>,
}

impl Picked {
    fn target(&self) -> String {
        format!("{}/{}", self.kind, self.name)
    }

    fn is_pod(&self) -> bool {
        self.kind == "pod"
    }
}

fn namespaced(mut args: Vec<String>, namespace: Option<&str>) -> Vec<String> {
    if let Some(ns) = namespace {
        args.extend(["--namespace".into(), ns.into()]);
    }
    args
}

fn run(kubectl: &Kubectl, args: &[String]) -> Result<String, String> {
    kubectl.run(&args.iter().map(String::as_str).collect::<Vec<_>>(), None)
}

/// Normalises `deploy/web`, `pods/x`, `web` (a pod) to a [`Picked`].
fn from_arg(text: &str, namespace: Option<String>) -> Result<Picked, String> {
    let text = safe_arg(text, "target")?;
    let (kind, name) = text.split_once('/').unwrap_or(("pod", &text));
    let kind = match kind.to_lowercase().as_str() {
        "po" | "pods" => "pod".to_string(),
        "deploy" | "deployments" => "deployment".into(),
        "sts" | "statefulsets" => "statefulset".into(),
        "ds" | "daemonsets" => "daemonset".into(),
        "rs" | "replicasets" => "replicaset".into(),
        "svc" | "services" => "service".into(),
        "jobs" => "job".into(),
        other => other.trim_end_matches(".apps").to_string(),
    };
    Ok(Picked { kind, name: name.into(), namespace, labels: Vec::new(), ports: Vec::new() })
}

/// The resource at 1-based `line` of a manifest, as the editor sees it.
fn from_file(file: &str, line: usize) -> Result<Picked, String> {
    let resources = crate::buffers::load(std::path::Path::new(file))?;
    let line = line.saturating_sub(1);
    let doc =
        resources.into_iter().find(|r| (r.start..r.end).contains(&line)).ok_or("the cursor is not inside a resource")?;
    let kind = doc.kind.clone().ok_or("the resource under the cursor has no kind")?;
    let name = doc.name.clone().ok_or("the resource under the cursor has no metadata.name")?;
    Ok(Picked {
        kind: kind.to_lowercase(),
        name: safe_arg(&name, "name")?,
        namespace: doc.namespace.clone(),
        labels: doc.labels.clone(),
        ports: doc.ports.clone(),
    })
}

fn from_menu(kubectl: &Kubectl, namespace: Option<&str>, resources: &str, what: &str) -> Result<Picked, String> {
    let args = namespaced(vec!["get".into(), resources.into(), "-o".into(), "name".into()], namespace);
    let names: Vec<String> = run(kubectl, &args)?.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
    if names.is_empty() {
        let ns = namespace.map(String::from).unwrap_or_else(|| kubectl.effective_namespace());
        return Err(format!("no {what} in namespace {ns}"));
    }
    let chosen = choose(&names, None, &format!("{} in {}", capitalise(what), kubectl.current_context()))?;
    from_arg(&chosen, namespace.map(String::from))
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn pick(kubectl: &Kubectl, opts: &Options, resources: &str, what: &str) -> Result<Picked, String> {
    let mut picked = if let (Some(file), Some(line)) = (&opts.file, opts.line) {
        from_file(file, line)?
    } else if let Some(t) = &opts.target {
        from_arg(t, None)?
    } else {
        return from_menu(kubectl, opts.namespace.as_deref(), resources, what);
    };
    if picked.namespace.is_none() {
        picked.namespace = opts.namespace.clone();
    }
    Ok(picked)
}

/// `app=web,tier=front` for the pods an object selects.
fn selector(kubectl: &Kubectl, p: &Picked) -> Option<String> {
    let join = |labels: &[(String, String)]| labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
    if !p.labels.is_empty() {
        return Some(join(&p.labels));
    }
    let object = get_json(kubectl, p).ok()?;
    let labels = if p.kind == "service" { &object["spec"]["selector"] } else { &object["spec"]["selector"]["matchLabels"] };
    let pairs: Vec<(String, String)> = labels
        .as_object()?
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    (!pairs.is_empty()).then(|| join(&pairs))
}

fn get_json(kubectl: &Kubectl, p: &Picked) -> Result<Value, String> {
    let args = namespaced(vec!["get".into(), p.target(), "-o".into(), "json".into()], p.namespace.as_deref());
    serde_json::from_str(&run(kubectl, &args)?).map_err(|e| e.to_string())
}

/// `(name, ready)` of the pods matching `selector`.
fn pods(kubectl: &Kubectl, namespace: Option<&str>, selector: &str) -> Result<Vec<(String, bool)>, String> {
    let args = namespaced(
        vec!["get".into(), "pods".into(), format!("--selector={selector}"), "-o".into(), "json".into()],
        namespace,
    );
    let list: Value = serde_json::from_str(&run(kubectl, &args)?).map_err(|e| e.to_string())?;
    Ok(list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
        .filter_map(|p| {
            let name = p["metadata"]["name"].as_str()?.to_string();
            Some((name, p["status"]["phase"] == "Running"))
        })
        .collect())
}

fn context_line(kubectl: &Kubectl, namespace: Option<&str>) -> String {
    let ns = namespace.map(String::from).unwrap_or_else(|| kubectl.effective_namespace());
    format!("namespace {ns}, {}", kubectl.current_context())
}

// ---------------------------------------------------------------------------
// Logs

/// `kube-lsp logs` — follows logs until Ctrl+C. For a workload or Service it
/// follows every pod it selects, picks up pods created later (a rollout, a
/// scale-up) and reconnects when a container restarts.
pub fn logs(kubectl: &Kubectl, opts: Options) -> Result<(), String> {
    let picked = pick(kubectl, &opts, "pods,deployments,statefulsets,daemonsets,jobs", "pods and workloads")?;
    let ns = picked.namespace.as_deref();
    let label = picked.target();
    let source = if picked.is_pod() {
        Source::Pod(picked.name.clone())
    } else if let Some(sel) = selector(kubectl, &picked) {
        Source::Selector(sel)
    } else {
        // Nothing to watch for (a CronJob, say): let kubectl pick a pod.
        println!("Following logs of {label} ({}). Ctrl+C to stop.\n", context_line(kubectl, ns));
        let mut args = namespaced(vec!["logs".into(), label, "--follow".into(), "--prefix".into()], ns);
        args.extend(container_args(&opts)?);
        args.push(format!("--tail={}", opts.tail.unwrap_or(200)));
        let code = kubectl.exec_interactive(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        return if code == 0 { Ok(()) } else { Err(format!("kubectl exited with status {code}")) };
    };
    let what = match &source {
        Source::Pod(_) => label.clone(),
        Source::Selector(sel) => format!("{label} (pods with {sel})"),
    };
    println!("Following logs of {what} ({}). Ctrl+C to stop.\n", context_line(kubectl, ns));
    follow(kubectl, ns, &source, &container_args(&opts)?, opts.tail.unwrap_or(200))
}

fn container_args(opts: &Options) -> Result<Vec<String>, String> {
    Ok(match &opts.container {
        Some(c) => vec!["--container".into(), safe_arg(c, "container")?],
        None => vec!["--all-containers=true".into()],
    })
}

enum Source {
    Pod(String),
    Selector(String),
}

struct Stream {
    child: Child,
    errors: Arc<Mutex<String>>,
}

fn follow(kubectl: &Kubectl, ns: Option<&str>, source: &Source, containers: &[String], tail: u32) -> Result<(), String> {
    let mut running: HashMap<String, Stream> = HashMap::new();
    // When each pod's stream last ended, to resume from there.
    let mut ended: HashMap<String, SystemTime> = HashMap::new();
    let mut last_error: HashMap<String, String> = HashMap::new();
    let mut known: HashSet<String> = HashSet::new();
    let mut first = true;
    let mut list_error = String::new();
    loop {
        let found = match source {
            Source::Pod(name) => {
                let args = namespaced(vec!["get".into(), format!("pod/{name}"), "-o".into(), "name".into()], ns);
                match kubectl.exec(&args.iter().map(String::as_str).collect::<Vec<_>>(), None) {
                    out if out.success => Ok(vec![name.clone()]),
                    out if out.error_text().contains("NotFound") => Ok(Vec::new()),
                    out => Err(out.error_text()),
                }
            }
            Source::Selector(sel) => pods(kubectl, ns, sel).map(|p| p.into_iter().map(|(n, _)| n).collect()),
        };
        let pods: Vec<String> = match found {
            Ok(p) => {
                list_error.clear();
                p
            }
            Err(e) => {
                if e != list_error {
                    note(&format!("can't list pods: {}", e.lines().next().unwrap_or_default()));
                    list_error = e;
                }
                std::thread::sleep(POLL);
                continue;
            }
        };
        if first && pods.is_empty() {
            note("no pods yet; waiting for some to start");
        }
        for gone in known.iter().filter(|k| !pods.contains(k)).cloned().collect::<Vec<_>>() {
            note(&format!("pod/{gone} is gone"));
            known.remove(&gone);
            ended.remove(&gone);
            last_error.remove(&gone);
            if let Some(mut s) = running.remove(&gone) {
                let _ = s.child.kill();
            }
        }
        for pod in &pods {
            if let Some(s) = running.get_mut(pod) {
                if !matches!(s.child.try_wait(), Ok(Some(_))) {
                    continue; // still streaming
                }
                let err = s.errors.lock().unwrap().trim().to_string();
                running.remove(pod);
                ended.insert(pod.clone(), SystemTime::now());
                if last_error.get(pod) != Some(&err) {
                    let why = err.lines().last().map(|l| format!(": {l}")).unwrap_or_default();
                    note(&format!("pod/{pod}: stream ended{why}; reconnecting"));
                    last_error.insert(pod.clone(), err);
                }
                continue; // reconnect on the next round, once it can work
            }
            let mut args = vec!["logs".to_string(), format!("pod/{pod}"), "--follow".into(), "--prefix".into()];
            args.extend(containers.iter().cloned());
            match ended.get(pod) {
                Some(t) => args.push(format!("--since-time={}", rfc3339(*t))),
                None if first => args.push(format!("--tail={tail}")),
                None => {} // a new pod: everything it has logged
            }
            let args = namespaced(args, ns);
            if !known.contains(pod) {
                note(&format!("following pod/{pod}{}", if first { "" } else { " (new)" }));
                known.insert(pod.clone());
            }
            let mut cmd = kubectl.stream_command(&args.iter().map(String::as_str).collect::<Vec<_>>());
            let mut child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("failed to run kubectl: {e}"))?;
            let errors = Arc::new(Mutex::new(String::new()));
            if let Some(mut pipe) = child.stderr.take() {
                let errors = errors.clone();
                std::thread::spawn(move || {
                    let mut text = String::new();
                    let _ = pipe.read_to_string(&mut text);
                    *errors.lock().unwrap() = text;
                });
            }
            running.insert(pod.clone(), Stream { child, errors });
        }
        first = false;
        let wake = Instant::now() + POLL;
        while Instant::now() < wake {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// A status line between the log lines.
fn note(text: &str) {
    println!("── {text}");
}

/// `2024-01-02T03:04:05Z`
fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil from days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

// ---------------------------------------------------------------------------
// Shell

/// Tries bash, then sh, so the prompt is as good as the image allows.
const SHELL: &str = "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi";

/// `kube-lsp shell` — an interactive shell in a pod of the resource.
pub fn shell(kubectl: &Kubectl, opts: Options) -> Result<(), String> {
    let picked = pick(kubectl, &opts, "pods,deployments,statefulsets,daemonsets", "pods and workloads")?;
    let ns = picked.namespace.as_deref();
    let pod = if picked.is_pod() {
        picked.name.clone()
    } else {
        let sel = selector(kubectl, &picked).ok_or_else(|| format!("{} selects no pods", picked.target()))?;
        let pods = pods(kubectl, ns, &sel)?;
        let ready: Vec<String> = pods.iter().filter(|(_, r)| *r).map(|(n, _)| n.clone()).collect();
        if ready.is_empty() {
            return Err(format!("{} has no running pods", picked.target()));
        }
        choose(&ready, None, &format!("Pods of {}", picked.target()))?
    };
    let container = match &opts.container {
        Some(c) => safe_arg(c, "container")?,
        None => {
            let args = namespaced(
                vec!["get".into(), format!("pod/{pod}"), "-o".into(), "jsonpath={.spec.containers[*].name}".into()],
                ns,
            );
            let names: Vec<String> = run(kubectl, &args)?.split_whitespace().map(String::from).collect();
            choose(&names, None, &format!("Containers of pod/{pod}"))?
        }
    };
    println!("Shell in pod/{pod}, container {container} ({}). Type `exit` to leave.\n", context_line(kubectl, ns));
    let mut args = namespaced(vec!["exec".into(), "-it".into(), format!("pod/{pod}"), "-c".into(), container], ns);
    args.extend(["--".into(), "sh".into(), "-c".into(), SHELL.into()]);
    let code = kubectl.exec_interactive(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    match code {
        0 | 130 => Ok(()),
        // `sh` itself is missing (distroless images and the like).
        126 | 127 => Err(format!(
            "the container has no shell. Try `kubectl debug -it pod/{pod} --image=busybox --target={}`",
            opts.container.as_deref().unwrap_or("<container>")
        )),
        _ => Err(format!("kubectl exited with status {code}")),
    }
}

// ---------------------------------------------------------------------------
// Port-forward

/// Ports an object exposes: Service ports, or its containers' ports.
fn ports_of(object: &Value, kind: &str) -> Vec<u16> {
    let num = |v: &Value| v.as_u64().and_then(|p| u16::try_from(p).ok());
    if kind == "service" {
        return object["spec"]["ports"].as_array().into_iter().flatten().filter_map(|p| num(&p["port"])).collect();
    }
    let spec = if kind == "pod" { &object["spec"] } else { &object["spec"]["template"]["spec"] };
    spec["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["ports"].as_array().into_iter().flatten())
        .filter_map(|p| num(&p["containerPort"]))
        .collect()
}

/// `kube-lsp port-forward [TARGET] [PORT | LOCAL:REMOTE …]` — forwards until
/// Ctrl+C and reconnects when the pod behind it is replaced.
pub fn port_forward(kubectl: &Kubectl, opts: Options) -> Result<(), String> {
    let picked = pick(kubectl, &opts, "services,pods,deployments,statefulsets", "Services, pods and workloads")?;
    let ns = picked.namespace.as_deref();
    let mappings: Vec<(u16, u16)> = if opts.rest.is_empty() {
        let mut ports = picked.ports.clone();
        if ports.is_empty() {
            ports = ports_of(&get_json(kubectl, &picked)?, &picked.kind);
        }
        let remote: Vec<u16> = match ports.as_slice() {
            [] => return Err(format!("{} declares no ports; pass one, e.g. `port-forward {} 8080`", picked.target(), picked.target())),
            [one] => vec![*one],
            _ => {
                let mut choices: Vec<String> = ports.iter().map(u16::to_string).collect();
                choices.push("all".into());
                match choose(&choices, None, &format!("Ports of {}", picked.target()))?.as_str() {
                    "all" => ports.clone(),
                    p => vec![p.parse().map_err(|_| "not a port")?],
                }
            }
        };
        let mut out: Vec<(u16, u16)> = Vec::new();
        for r in remote {
            let taken: Vec<u16> = out.iter().map(|m| m.0).collect();
            out.push((crate::forward::local_port(r, &taken).ok_or("no free local port")?, r));
        }
        out
    } else {
        opts.rest.iter().map(|p| parse_mapping(p)).collect::<Result<_, _>>()?
    };
    let mut args = vec!["port-forward".to_string(), picked.target()];
    args.extend(mappings.iter().map(|(l, r)| format!("{l}:{r}")));
    let args = namespaced(args, ns);
    println!("Port-forwarding {} ({}). Ctrl+C to stop.", picked.target(), context_line(kubectl, ns));
    for (l, r) in &mappings {
        println!("  http://localhost:{l}  →  {r}");
    }
    println!();
    loop {
        let started = Instant::now();
        let code = kubectl.exec_interactive(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        // A quick failure is a real error (bad port, no such object).
        if started.elapsed() < Duration::from_secs(5) {
            return Err(format!("kubectl exited with status {code}"));
        }
        note("connection lost; reconnecting");
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// `8080` or `8080:80`.
fn parse_mapping(text: &str) -> Result<(u16, u16), String> {
    let bad = || format!("not a port or LOCAL:REMOTE pair: {text}");
    match text.split_once(':') {
        Some((l, r)) => Ok((l.parse().map_err(|_| bad())?, r.parse().map_err(|_| bad())?)),
        None => {
            let p: u16 = text.parse().map_err(|_| bad())?;
            Ok((crate::forward::local_port(p, &[]).unwrap_or(p), p))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_secs(1_709_251_199)), "2024-02-29T23:59:59Z");
        assert_eq!(rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn reads_targets() {
        assert_eq!(from_arg("deploy/web", None).unwrap().target(), "deployment/web");
        assert_eq!(from_arg("web-123", None).unwrap().target(), "pod/web-123");
        assert_eq!(from_arg("svc/db", None).unwrap().kind, "service");
        assert!(from_arg("--all", None).is_err());
        assert_eq!(parse_mapping("8080:80"), Ok((8080, 80)));
        assert!(parse_mapping("x").is_err());
    }

    #[test]
    fn finds_ports() {
        let svc: Value = serde_json::from_str(r#"{"spec":{"ports":[{"port":80},{"port":443}]}}"#).unwrap();
        assert_eq!(ports_of(&svc, "service"), [80, 443]);
        let deploy: Value =
            serde_json::from_str(r#"{"spec":{"template":{"spec":{"containers":[{"ports":[{"containerPort":8080}]},{}]}}}}"#)
                .unwrap();
        assert_eq!(ports_of(&deploy, "deployment"), [8080]);
    }
}
