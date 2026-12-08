//! Live status of each object, shown as inlay hints.

use super::*;

impl Server {
    // -- live status ---------------------------------------------------------

    /// Answers from what is known; unknown or old states are fetched in the
    /// background, and the client is asked to refresh when they change.
    pub(super) fn inlay_hints(&self, p: &Value) -> Value {
        let Some((uri, text)) = self.text(p).filter(|_| self.options.live_status) else { return json!([]) };
        let lines = yaml::lines(&text);
        let docs = yaml::parse(&lines);
        if uri_to_path(&uri).as_deref().is_some_and(|p| checks::is_patch(p) || helm::is_chart_file(p)) {
            return json!([]);
        }
        let first = p["range"]["start"]["line"].as_u64().unwrap_or(0) as usize;
        let last = p["range"]["end"]["line"].as_u64().map_or(usize::MAX, |l| l as usize);
        let mut objects = Vec::new();
        let mut hints = Vec::new();
        let mut stale = false;
        for doc in docs.iter().filter(|d| d.is_cluster_object(&lines) && d.name.is_some()) {
            let Ok((target, _)) = object_target(doc) else { continue };
            let object = status::Object {
                kind: doc.kind.clone().unwrap_or_default(),
                name: doc.name.clone().unwrap_or_default(),
                namespace: doc.namespace.clone(),
                target,
            };
            let (known, old) = self.live.store.get(&self.kubectl, &object);
            stale |= old;
            let line = doc.name_line.or(doc.kind_line).unwrap_or(doc.start);
            if let Some(state) = known.filter(|_| (first..=last).contains(&line)) {
                hints.push(json!({
                    "position": { "line": line, "character": utf16_len(lines[line]) },
                    "label": state.unwrap_or_else(|| "○ not in cluster".into()),
                    "paddingLeft": true,
                    "tooltip": "Live status from the cluster, refreshed while you look at it (setting: liveStatus)"
                }));
            }
            objects.push(object);
        }
        self.live.watched.lock().unwrap().insert(uri, (std::time::Instant::now(), objects));
        if stale {
            let _ = self.live.wake.lock().unwrap().send(());
        }
        Value::Array(hints)
    }

}

/// Keeps the status of watched documents current: every few seconds while
/// something is still changing, otherwise every 15 seconds.
pub(super) fn watch_live(client: Client, kubectl: Kubectl, live: Arc<Live>, wake: std::sync::mpsc::Receiver<()>, can_refresh: bool) {
    const LOOKED_AT: std::time::Duration = std::time::Duration::from_secs(120);
    std::thread::spawn(move || {
        let mut busy = false;
        loop {
            let wait = std::time::Duration::from_secs(if busy { 4 } else { 15 });
            if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) = wake.recv_timeout(wait) {
                return;
            }
            while wake.try_recv().is_ok() {} // one fetch for a burst of requests
            let objects: Vec<status::Object> = {
                let mut watched = live.watched.lock().unwrap();
                watched.retain(|_, (at, _)| at.elapsed() < LOOKED_AT);
                let mut all: Vec<status::Object> = watched.values().flat_map(|(_, o)| o.iter().cloned()).collect();
                all.sort_by(|a, b| (&a.namespace, &a.target).cmp(&(&b.namespace, &b.target)));
                all.dedup();
                all
            };
            if objects.is_empty() {
                busy = false;
                continue;
            }
            let changed = live.store.fetch(&kubectl, &objects);
            busy = objects.iter().any(|o| {
                live.store.get(&kubectl, o).0.flatten().is_some_and(|s| s.starts_with('⟳'))
            });
            if changed && can_refresh {
                client.request("workspace/inlayHint/refresh", Value::Null);
            }
        }
    });
}
