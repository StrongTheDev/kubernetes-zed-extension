//! Live status of the objects in a manifest (`✓ 3/3 ready`), shown as
//! inlay hints next to their names.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::kubectl::{is_connectivity_error, Kubectl};

/// How long a status is shown without being fetched again.
pub const FRESH: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// An object of a manifest, as the cluster names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Object {
    /// `Deployment`
    pub kind: String,
    pub name: String,
    pub namespace: Option<String>,
    /// `deployment/web`, `certificate.cert-manager.io/web`
    pub target: String,
}

#[derive(Default)]
pub struct Store {
    /// `None` = not in the cluster.
    known: Mutex<HashMap<String, (Instant, Option<String>)>>,
    down_until: Mutex<HashMap<String, Instant>>,
}

/// Objects without a namespace live in the session's default one.
fn key(identity: &str, default_ns: &Option<String>, o: &Object) -> String {
    let ns = o.namespace.as_ref().or(default_ns.as_ref()).map(String::as_str).unwrap_or_default();
    format!("{identity}|{ns}|{}", o.target)
}

impl Store {
    /// The last known status, and whether it should be fetched again.
    pub fn get(&self, kubectl: &Kubectl, o: &Object) -> (Option<Option<String>>, bool) {
        let (identity, default_ns) = (kubectl.identity(), kubectl.default_namespace());
        match self.known.lock().unwrap().get(&key(&identity, &default_ns, o)) {
            Some((at, s)) => (Some(s.clone()), at.elapsed() >= FRESH),
            None => (None, true),
        }
    }

    /// Keeps showing what is known, but fetches everything again.
    pub fn expire_all(&self) {
        let Some(old) = Instant::now().checked_sub(FRESH) else { return };
        for (at, _) in self.known.lock().unwrap().values_mut() {
            *at = (*at).min(old);
        }
    }

    /// Fetches the objects' status; true when anything changed.
    pub fn fetch(&self, kubectl: &Kubectl, objects: &[Object]) -> bool {
        let (identity, default_ns) = (kubectl.identity(), kubectl.default_namespace());
        if self.down_until.lock().unwrap().get(&identity).is_some_and(|t| Instant::now() < *t) {
            return false;
        }
        let mut by_ns: HashMap<Option<String>, Vec<&Object>> = HashMap::new();
        for o in objects {
            by_ns.entry(o.namespace.clone()).or_default().push(o);
        }
        let mut changed = false;
        for (ns, group) in by_ns {
            let mut args: Vec<String> = vec!["get".into()];
            args.extend(group.iter().map(|o| o.target.clone()));
            args.extend(["-o".into(), "json".into(), "--ignore-not-found".into()]);
            if let Some(ns) = &ns {
                args.extend(["--namespace".into(), ns.clone()]);
            }
            let out = kubectl.exec(&args.iter().map(String::as_str).collect::<Vec<_>>(), None);
            if !out.success {
                if is_connectivity_error(&out.error_text()) {
                    self.down_until.lock().unwrap().insert(identity, Instant::now() + RETRY_AFTER);
                    return changed;
                }
                continue; // e.g. a kind the cluster doesn't know
            }
            let found: Value = serde_json::from_str(&out.stdout).unwrap_or(Value::Null);
            let items: Vec<&Value> = match found["kind"].as_str() {
                Some("List") => found["items"].as_array().map(|a| a.iter().collect()).unwrap_or_default(),
                Some(_) => vec![&found],
                None => Vec::new(), // nothing found: empty output
            };
            let now = SystemTime::now();
            let mut known = self.known.lock().unwrap();
            for o in group {
                let item = items.iter().find(|i| i["kind"] == o.kind.as_str() && i["metadata"]["name"] == o.name.as_str());
                let status = item.map(|i| summary(&o.kind, i, now));
                let k = key(&identity, &default_ns, o);
                changed |= known.get(&k).is_none_or(|(_, old)| *old != status);
                known.insert(k, (Instant::now(), status));
            }
        }
        changed
    }
}

/// One line about an object's state, such as `✓ 3/3 ready · 2d`.
pub fn summary(kind: &str, o: &Value, now: SystemTime) -> String {
    let (spec, st) = (&o["spec"], &o["status"]);
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    let mark = |ok: bool| if ok { "✓" } else { "⟳" };
    let text = match kind {
        "Deployment" | "StatefulSet" | "ReplicaSet" => {
            let want = spec["replicas"].as_u64().unwrap_or(1);
            let ready = n(&st["readyReplicas"]);
            let updating = kind != "ReplicaSet" && n(&st["updatedReplicas"]) < want;
            let paused = if spec["paused"] == true { " · paused" } else { "" };
            let rolling = if updating && want > 0 { " · rolling out" } else { "" };
            format!("{} {ready}/{want} ready{rolling}{paused}", mark(ready >= want && !updating))
        }
        "DaemonSet" => {
            let (ready, want) = (n(&st["numberReady"]), n(&st["desiredNumberScheduled"]));
            format!("{} {ready}/{want} ready", mark(ready >= want))
        }
        "Pod" => pod(o),
        "Job" => {
            let done = n(&st["succeeded"]);
            let want = spec["completions"].as_u64().unwrap_or(1);
            let failed = condition(st, "Failed") == Some(true);
            if failed {
                format!("✗ failed ({} failed pods)", n(&st["failed"]))
            } else {
                format!("{} {done}/{want} complete", mark(done >= want))
            }
        }
        "CronJob" => {
            let active = st["active"].as_array().map_or(0, Vec::len);
            let last = st["lastScheduleTime"].as_str().and_then(|t| age(t, now));
            match (spec["suspend"] == true, last) {
                (true, _) => "⏸ suspended".to_string(),
                (_, Some(a)) => format!("✓ last run {a} ago{}", if active > 0 { format!(" · {active} running") } else { String::new() }),
                (_, None) => "· not run yet".to_string(),
            }
        }
        "Service" => {
            let kind = spec["type"].as_str().unwrap_or("ClusterIP");
            let ip = spec["clusterIP"].as_str().unwrap_or_default();
            match kind {
                "LoadBalancer" => match lb_address(st) {
                    Some(a) => format!("✓ LoadBalancer {a}"),
                    None => "⟳ LoadBalancer pending".to_string(),
                },
                "ExternalName" => format!("· ExternalName {}", spec["externalName"].as_str().unwrap_or_default()),
                _ if ip == "None" => format!("· {kind}, headless"),
                _ => format!("· {kind} {ip}"),
            }
        }
        "Ingress" => match lb_address(st) {
            Some(a) => format!("✓ {a}"),
            None => "⟳ no address yet".to_string(),
        },
        "PersistentVolumeClaim" | "PersistentVolume" => {
            let phase = st["phase"].as_str().unwrap_or("Unknown");
            let size = st["capacity"]["storage"].as_str().or(spec["capacity"]["storage"].as_str());
            let ok = phase == "Bound" || phase == "Available";
            format!("{} {phase}{}", if ok { "✓" } else { "⟳" }, size.map(|s| format!(" · {s}")).unwrap_or_default())
        }
        "HorizontalPodAutoscaler" => {
            format!("· {} replicas (wants {})", n(&st["currentReplicas"]), n(&st["desiredReplicas"]))
        }
        "ConfigMap" | "Secret" => {
            let keys = ["data", "binaryData"].iter().filter_map(|k| o[k].as_object()).map(|m| m.len()).sum::<usize>();
            format!("· {keys} key{}", if keys == 1 { "" } else { "s" })
        }
        "Namespace" => format!("· {}", st["phase"].as_str().unwrap_or("Active")),
        _ => match condition(st, "Ready").or(condition(st, "Available")) {
            Some(true) => "✓ ready".to_string(),
            Some(false) => format!("✗ not ready{}", reason(st, "Ready").map(|r| format!(": {r}")).unwrap_or_default()),
            None => "· in cluster".to_string(),
        },
    };
    match o["metadata"]["creationTimestamp"].as_str().and_then(|t| age(t, now)) {
        Some(a) => format!("{text} · {a}"),
        None => text,
    }
}

fn pod(o: &Value) -> String {
    let st = &o["status"];
    let containers: Vec<&Value> = st["containerStatuses"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let restarts: u64 = containers.iter().map(|c| c["restartCount"].as_u64().unwrap_or(0)).sum();
    let ready = containers.iter().filter(|c| c["ready"] == true).count();
    let init: Vec<&Value> = st["initContainerStatuses"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    let trouble = containers.iter().chain(&init).find_map(|c| {
        let r = c["state"]["waiting"]["reason"].as_str().or(c["state"]["terminated"]["reason"].as_str())?;
        (r != "Completed" && r != "ContainerCreating" && r != "PodInitializing").then_some(r)
    });
    let restarts = if restarts > 0 { format!(" · {restarts} restarts") } else { String::new() };
    let phase = st["phase"].as_str().unwrap_or("Unknown");
    match trouble {
        Some(r) => format!("✗ {r}{restarts}"),
        None if phase == "Running" => {
            format!("{} Running {ready}/{}{restarts}", if ready == containers.len() { "✓" } else { "⟳" }, containers.len())
        }
        None if phase == "Succeeded" => "✓ Succeeded".to_string(),
        None if phase == "Failed" => format!("✗ Failed{restarts}"),
        None => format!("⟳ {phase}{restarts}"),
    }
}

fn condition(status: &Value, kind: &str) -> Option<bool> {
    let c = status["conditions"].as_array()?.iter().find(|c| c["type"] == kind)?;
    Some(c["status"] == "True")
}

fn reason(status: &Value, kind: &str) -> Option<String> {
    let c = status["conditions"].as_array()?.iter().find(|c| c["type"] == kind)?;
    c["reason"].as_str().map(String::from)
}

fn lb_address(status: &Value) -> Option<String> {
    let all: Vec<String> = status["loadBalancer"]["ingress"]
        .as_array()?
        .iter()
        .filter_map(|i| i["ip"].as_str().or(i["hostname"].as_str()).map(String::from))
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// `3d`, `5h`, `12m`, `40s` since an RFC 3339 time.
pub fn age(time: &str, now: SystemTime) -> Option<String> {
    let then = parse_rfc3339(time)?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let s = (now - then).max(0);
    Some(match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{}m", s / 60),
        7200..=172_799 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    })
}

/// Seconds since the epoch of `2024-01-02T03:04:05Z` (fractions and offsets allowed).
pub fn parse_rfc3339(t: &str) -> Option<i64> {
    let num = |s: &str| s.parse::<i64>().ok();
    let (date, rest) = t.split_once(['T', 't', ' '])?;
    let mut d = date.splitn(3, '-');
    let (y, m, day) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    let time = rest.get(..8)?;
    let mut parts = time.splitn(3, ':');
    let (hh, mm, ss) = (num(parts.next()?)?, num(parts.next()?)?, num(parts.next()?)?);
    let zone = rest[8..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone {
        "" | "Z" | "z" => 0,
        z => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (h, m) = z[1..].split_once(':').unwrap_or((&z[1..], "0"));
            sign * (num(h)? * 3600 + num(m)? * 60)
        }
    };
    // Days from civil (Howard Hinnant).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: &str) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(parse_rfc3339(t).unwrap() as u64)
    }

    #[test]
    fn parses_times() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59.123+01:00"), Some(1_709_251_199 - 3600));
        assert_eq!(age("2024-01-01T00:00:00Z", at("2024-01-03T01:00:00Z")).as_deref(), Some("2d"));
        assert_eq!(age("2024-01-01T00:00:00Z", at("2024-01-01T00:00:30Z")).as_deref(), Some("30s"));
    }

    #[test]
    fn summarises() {
        let now = at("2024-01-02T00:00:00Z");
        let deploy: Value = serde_json::from_str(
            r#"{"metadata":{"creationTimestamp":"2024-01-01T00:00:00Z"},"spec":{"replicas":3},"status":{"readyReplicas":2,"updatedReplicas":3}}"#,
        )
        .unwrap();
        assert_eq!(summary("Deployment", &deploy, now), "⟳ 2/3 ready · 24h");
        let pod: Value = serde_json::from_str(
            r#"{"status":{"phase":"Running","containerStatuses":[{"ready":false,"restartCount":4,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}]}}"#,
        )
        .unwrap();
        assert_eq!(summary("Pod", &pod, now), "✗ CrashLoopBackOff · 4 restarts");
        let svc: Value = serde_json::from_str(r#"{"spec":{"type":"ClusterIP","clusterIP":"10.0.0.1"}}"#).unwrap();
        assert_eq!(summary("Service", &svc, now), "· ClusterIP 10.0.0.1");
        let secret: Value = serde_json::from_str(r#"{"data":{"a":"eA==","b":"eQ=="}}"#).unwrap();
        assert_eq!(summary("Secret", &secret, now), "· 2 keys");
    }
}
